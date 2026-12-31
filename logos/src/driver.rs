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
use std::path::Path;

use crate::layout::{DataDir, DirListing, FileId};
use crate::memtable::MemTable;
use crate::sst::SSTable;
use crate::wal::WriteAheadLog;
use crate::{Entry, Error, Value};

use bon::bon;

pub struct Driver {
    master: MemTable,
    wal: WriteAheadLog,
    data_dir: DataDir,
    file_id: FileId,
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
        let store = DataDir::open(data_dir)?;
        let (latest_file_id, master, wal) = Self::recover(&store, memtable_capacity)?;

        Ok(Self {
            master,
            wal,
            data_dir: store,
            file_id: latest_file_id,
        })
    }

    /// Startup operation that synchronizes and reconciles state persisted on disk
    /// 1. Scan directory to collect ssts and wals
    /// 2. Delete stale WAL files that have already been flushed + uncommitted tmp files
    /// 3. Replay remaining WAL files in ascending order
    fn recover(
        store: &DataDir,
        memtable_capacity: usize,
    ) -> Result<(FileId, MemTable, WriteAheadLog), Error> {
        // 1. Scan directory and collect SST and WAL files
        let DirListing { ssts, wals } = store.scan()?;

        // 2. Find .wal files that have not been flushed to disk
        let (stale, pending): (Vec<FileId>, Vec<FileId>) = wals
            .into_iter()
            .partition(|file_id| ssts.binary_search(file_id).is_ok());

        for file_id in stale {
            if let Err(err) = store.remove_wal(file_id) {
                tracing::error!(file_id, %err, "unable to remove stale WAL");
            }
        }
        store.remove_tmp_files()?;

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
        let (wal, latest_file_id) = match pending.split_last() {
            Some((&newest, older)) => {
                for &file_id in older {
                    // Tags warnings from `recover` with the WAL they came from
                    let _span = tracing::warn_span!("recover_wal", file_id).entered();
                    let wal_bytes = store.read_wal(file_id)?;
                    let records = WriteAheadLog::recover(&wal_bytes).records;
                    tracing::debug!(records = records.len(), "replaying non-persisted WAL");
                    let new_memtable = replay_wal(records, memtable_capacity);
                    flush_memtable(store, &new_memtable, file_id)?
                }

                // Reload most-recent WAL as the new master MemTable
                let _span = tracing::warn_span!("recover_wal", file_id = newest).entered();
                let wal_file = store.open_wal(newest)?;
                let (wal, records) = WriteAheadLog::reopen(wal_file)?;
                tracing::debug!(records = records.len(), "replaying latest WAL");
                master = replay_wal(records, memtable_capacity);
                (wal, newest)
            }
            None => {
                let new_file_id = ssts.last().map_or(0, |last| last + 1);
                let wal = WriteAheadLog::new(store.create_wal(new_file_id)?);
                (wal, new_file_id)
            }
        };

        Ok((latest_file_id, master, wal))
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
        let next_file_id = self.file_id + 1;
        let wal_file = self.data_dir.create_wal(next_file_id)?;
        let next_wal = WriteAheadLog::new(wal_file);
        if let Err(err) = flush_memtable(&self.data_dir, &self.master, self.file_id) {
            let _ = self.data_dir.remove_wal(next_file_id);
            return Err(err);
        }
        let old_file_id = self.file_id;
        self.wal = next_wal;
        self.file_id = next_file_id;
        self.master.clear();

        if let Err(err) = self.data_dir.remove_wal(old_file_id) {
            tracing::warn!(file_id = old_file_id, %err, "unable to remove flushed WAL");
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
                for i in (0..self.file_id).rev() {
                    let entries = SSTable::from_bytes(self.data_dir.read_sst(i)?)?.entries;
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
}

/// Writes `memtable` to `{file_id}.sst`.
fn flush_memtable(store: &DataDir, memtable: &MemTable, file_id: FileId) -> Result<(), Error> {
    let bytes = SSTable::from(memtable).into_bytes()?;
    store.write_sst(file_id, &bytes)?;

    Ok(())
}
