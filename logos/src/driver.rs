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

use crate::layout::{DataDir, DirListing};
use crate::manifest::{Manifest, TableMeta};
use crate::memtable::MemTable;
use crate::table::SSTable;
use crate::wal::WriteAheadLog;
use crate::{Entry, Error, FileId, Value};

use bon::bon;

pub struct Driver {
    master: MemTable,
    wal: WriteAheadLog,
    data_dir: DataDir,
    manifest: Manifest,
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
        let (master, wal, manifest) = Self::recover(&store, memtable_capacity)?;

        Ok(Self {
            master,
            wal,
            data_dir: store,
            manifest,
        })
    }

    /// Startup operation that synchronizes and reconciles state persisted on disk
    /// 1. Scan directory to collect ssts and wals
    /// 2. Delete stale WAL files that have already been flushed + uncommitted tmp files
    /// 3. Replay remaining WAL files in ascending order
    fn recover(
        dir: &DataDir,
        memtable_capacity: usize,
    ) -> Result<(MemTable, WriteAheadLog, Manifest), Error> {
        let manifest = dir.read_manifest()?;

        // 1. Scan directory and collect SST and WAL files
        let DirListing { ssts, wals } = dir.scan()?;

        if manifest.is_none() && (!wals.is_empty() || !ssts.is_empty()) {
            return Err(Error::StartupError);
        }

        let manifest = match manifest {
            Some(m) => m,
            None => {
                let manifest = Manifest::default();
                dir.write_manifest(&manifest.into_bytes()?)?;
                manifest
            }
        };

        // 2. Find .wal files that have not been flushed to disk
        let (stale, pending): (Vec<FileId>, Vec<FileId>) =
            wals.into_iter().partition(|&id| id < manifest.min_wal);

        for file_id in stale {
            if let Err(err) = dir.remove_wal(file_id) {
                tracing::error!(file_id, %err, "unable to remove stale WAL");
            }
        }
        if let Err(err) = dir.remove_tmp_files() {
            tracing::error!(%err, "error removing tmp files");
        };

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

        let (wal, records) = match pending.as_slice() {
            [] => {
                let new_file_id = manifest.min_wal;
                (
                    WriteAheadLog::new(new_file_id, dir.create_wal(new_file_id)?),
                    Vec::new(),
                )
            }
            &[id] => WriteAheadLog::reopen(id, dir.open_wal(id)?)?,
            _ => return Err(Error::StartupError),
        };
        let master = replay_wal(records, memtable_capacity);

        Ok((master, wal, manifest))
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
        let old_id = self.wal.id;
        let next_id = self.manifest.next_file_id;

        let table = flush_memtable(&self.data_dir, &self.master, old_id)?;
        let next = self.manifest.with_flush(table, next_id);
        self.data_dir.write_manifest(&next.into_bytes()?)?;
        self.manifest = next;

        let wal_file = self.data_dir.create_wal(next_id)?;
        let next_wal = WriteAheadLog::new(next_id, wal_file);
        self.wal = next_wal;
        self.master.clear();

        if let Err(err) = self.data_dir.remove_wal(old_id) {
            tracing::warn!(file_id = old_id, %err, "unable to remove flushed WAL");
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
                for table in self.manifest.tables() {
                    if !table.may_contain(key) {
                        continue;
                    }

                    let sst = self.data_dir.read_sst(table.id)?;
                    for entry in sst.entries {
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
fn flush_memtable(
    store: &DataDir,
    memtable: &MemTable,
    file_id: FileId,
) -> Result<TableMeta, Error> {
    let sst = SSTable::from(memtable);
    let bytes = sst.into_bytes()?;
    store.write_sst(file_id, &bytes)?;

    let min_key = sst
        .entries
        .first()
        .map(|e| e.key.clone())
        .unwrap_or_default();
    let max_key = sst
        .entries
        .last()
        .map(|e| e.key.clone())
        .unwrap_or_default();

    Ok(TableMeta {
        id: file_id,
        size_bytes: bytes.len() as u64,
        min_key,
        max_key,
    })
}
