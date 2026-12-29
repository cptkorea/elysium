//! Coordinator for a simplified LSM-style key-value store.
//!
//! [`Driver`] is the common interface for writes, deletes, and reads. Every mutation
//! is appended to a [`WriteAheadLog`] and fsynced, then applied to an in-memory [`MemTable`].
//!
//! # Current limits
//! In-process handle for a memtable plus a sequence of SSTable files.
//! All mutating methods take `&mut self`, reads also take `&mut self`,
//! preventing concurrent read/writes.
//!
//! Opening a `Driver` always starts with an empty memtable and offset `0`.
//! Existing SSTables in `data_dir` are left on disk and ignored.
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

use crate::layout::{DirListing, Layout, Lsn};
use crate::memtable::MemTable;
use crate::wal::WriteAheadLog;
use crate::{Entry, Error, Value, codec};

use bon::bon;

#[derive(Deserialize, Serialize)]
struct SSTable {
    entries: Vec<Entry>,
}

impl From<&MemTable> for SSTable {
    fn from(value: &MemTable) -> Self {
        SSTable {
            entries: value.items(),
        }
    }
}

impl SSTable {
    pub fn into_bytes(&self) -> Result<Vec<u8>, Error> {
        codec::encode(self)
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        codec::decode(&bytes)
    }
}

pub struct Driver {
    master: MemTable,
    wal: WriteAheadLog,
    layout: Layout,
    lsn: Lsn,
}

#[bon]
impl Driver {
    /// Opens a driver rooted at `data_dir`.
    ///
    /// Any writes that were logged to a WAL but not yet flushed are
    /// recovered into the master memtable, so the driver resumes where
    /// the last run stopped.
    #[builder]
    pub fn new(
        #[builder(default = 10_000)] memtable_capacity: usize,
        data_dir: &Path,
    ) -> Result<Self, Error> {
        let layout = Layout::open(data_dir)?;
        let (latest_lsn, master, wal) = Self::recover(&layout, memtable_capacity)?;

        Ok(Self {
            master,
            wal,
            layout,
            lsn: latest_lsn,
        })
    }

    /// Startup operation that synchronizes and reconciles state persisted on disk
    /// 1. Scan directory to collect sst, wals, and tmp sst files
    /// 2. Delete stale WAL files that have already been flushed + uncommitted tmp sst files
    /// 3. Replay remaining WAL files in ascending order
    fn recover(
        layout: &Layout,
        memtable_capacity: usize,
    ) -> Result<(Lsn, MemTable, WriteAheadLog), Error> {
        // 1. Scan directory and collect SST, WAL, and tmp SST files
        let DirListing {
            ssts,
            wals,
            sst_tmps,
        } = layout.scan()?;

        // 2. Find .wal files that have not been flushed to disk
        let (stale, pending): (Vec<Lsn>, Vec<Lsn>) = wals
            .into_iter()
            .partition(|lsn| ssts.binary_search(lsn).is_ok());

        for lsn in stale {
            let wal_path = layout.wal_path(lsn);
            if let Err(err) = fs::remove_file(&wal_path) {
                tracing::error!(path = %wal_path.display(), "unable to remove stale WAL file {err:?}");
            }
        }

        for tmp_file in sst_tmps {
            if let Err(err) = fs::remove_file(&tmp_file) {
                tracing::error!(path=%tmp_file.display(), "unable to remove .sst.tmp file {err:?}");
            }
        }

        // 3. Replay all pending WALs in ascending order by writing to MemTable, then flushing
        fn replay_wal(records: Vec<Entry>, memtable_capacity: usize) -> MemTable {
            let mut memtable = MemTable::builder().capacity(memtable_capacity).build();
            for entry in records {
                if let Value::Put(v) = entry.value {
                    memtable.put(entry.key, v);
                } else {
                    memtable.delete(entry.key);
                }
            }
            memtable
        }

        let mut master = MemTable::builder().capacity(memtable_capacity).build();
        let (wal, latest_lsn) = match pending.split_last() {
            Some((&newest, older)) => {
                for &lsn in older {
                    let w_path = layout.wal_path(lsn);
                    let records = WriteAheadLog::recover(&w_path)?.records;
                    tracing::debug!(path=%w_path.display(), records = records.len(), "replaying non-persisted WAL");
                    let new_memtable = replay_wal(records, memtable_capacity);
                    flush_memtable(&layout, &new_memtable, lsn)?
                }

                // Reload most-recent WAL as the new master MemTable
                let newest_path = layout.wal_path(newest);
                let (wal, records) = WriteAheadLog::reopen(&newest_path)?;
                tracing::debug!(path=%newest_path.display(), records = records.len(), "replaying latest WAL");
                master = replay_wal(records, memtable_capacity);
                (wal, newest)
            }
            None => {
                let new_lsn = ssts.last().map_or(0, |last| last + 1);
                let wal_path = layout.wal_path(new_lsn);
                let wal = WriteAheadLog::create(&wal_path)?;
                (wal, new_lsn)
            }
        };

        Ok((latest_lsn, master, wal))
    }

    /// Inserts or overwrites `key` with `value`.
    ///
    /// If the memtable is at capacity, the driver flushes it to an SSTable file
    /// before returning.
    pub async fn write(&mut self, key: String, value: u32) -> Result<(), Error> {
        let entry = Entry {
            key,
            value: Value::Put(value),
        };
        self.wal.append(&entry)?;
        self.master.put(entry.key, value);

        if self.master.at_capacity() {
            self.flush_table().await?;
        }
        Ok(())
    }

    /// Deletes the value stored with `key`, if it exists.
    ///
    /// Internally, the driver records a tombstone and subsequent reads will
    /// return None until a newer value overwrites the tombstone.
    pub async fn delete(&mut self, key: String) -> Result<(), Error> {
        let entry = Entry {
            key,
            value: Value::Delete,
        };

        self.wal.append(&entry)?;
        self.master.delete(entry.key);
        if self.master.at_capacity() {
            self.flush_table().await?;
        }
        Ok(())
    }

    /// Handles driver state at capacity
    ///
    /// 1. Opens new write ahead log for next memtable
    /// 2. Flushes the current master memtable to disk
    /// 3. Clears the current memtable
    /// 4. Reaps the old WAL file
    pub async fn flush_table(&mut self) -> Result<(), Error> {
        let next_lsn = self.lsn + 1;
        let next_wal_path = self.layout.wal_path(next_lsn);
        let next_wal = WriteAheadLog::create(&next_wal_path)?;
        if let Err(err) = flush_memtable(&self.layout, &self.master, self.lsn) {
            let _ = fs::remove_file(&next_wal_path);
            return Err(err);
        }
        let old_wal_path = self.layout.wal_path(self.lsn);
        self.wal = next_wal;
        self.lsn = next_lsn;
        self.master.clear();

        if let Err(err) = fs::remove_file(&old_wal_path) {
            tracing::warn!(path = %old_wal_path.display(), %err, "unable to remove flushed WAL");
        }
        Ok(())
    }

    /// Reads the latest value stored with `key`, if it exists.
    ///
    /// The driver first scans the memtable, then checks SSTables written on
    /// disk in descending order
    pub async fn read(&mut self, key: &str) -> Result<Option<u32>, Error> {
        match self.master.get(key) {
            Some(Value::Put(v)) => Ok(Some(v)),
            Some(Value::Delete) => Ok(None),
            None => {
                // TODO: Handle sst files that don't exist?
                for i in (0..self.lsn).rev() {
                    let entries = self.read_sst(i)?.entries;
                    for entry in entries {
                        if &entry.key == key {
                            return Ok(match entry.value {
                                Value::Put(p) => Some(p),
                                Value::Delete => None,
                            });
                        }
                    }
                }
                Ok(None)
            }
        }
    }

    fn read_sst(&self, lsn: Lsn) -> Result<SSTable, Error> {
        let ss_path = self.layout.sst_path(lsn);
        let bytes = fs::read(&ss_path)?;
        Ok(SSTable::from_bytes(bytes)?)
    }
}

/// Writes `memtable` to `{lsn}.sst`.
fn flush_memtable(layout: &Layout, memtable: &MemTable, lsn: Lsn) -> Result<(), Error> {
    let bytes = SSTable::from(memtable).into_bytes()?;
    layout.write_sst(lsn, &bytes)?;

    Ok(())
}
