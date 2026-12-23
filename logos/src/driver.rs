//! Coordinator for a simplified LSM-style key-value store.
//!
//! [`Driver`] is the common interface for writes, deletes, and reads. Mutations
//! land in an in-memory [`MemTable`]. When that table reaches capacity, the
//! driver serializes it to an SSTable file under `data_dir` and starts a fresh
//! memtable.
//!
//! # Write path
//!
//! [`Driver::write`] stores `Value::Put(u32)`. [`Driver::delete`] stores a
//! tombstone, `Value::Delete`. Capacity is the number of unique keys in the
//! memtable, including tombstones. Overwriting an existing key does not
//! increase that count.
//!
//! # Read path
//!
//! [`Driver::read`] checks the memtable first. On a miss, it scans SSTable
//! files from newest to oldest (`{n-1}.sst` down to `0.sst`) and returns the
//! first matching entry. A tombstone yields `Ok(None)`, which hides any
//! older put for the same key.
//!
//! # On-disk layout
//!
//! Each flush writes `{offset}.sst` as a list of [`Entry`] values encoded
//! with the shared on-disk format in [`codec`](crate::codec). Files are
//! append-only in the sense that a flush always creates the next numbered file.
//!
//! # Current limits
//! In-process handle for a memtable plus a sequence of SSTable files.
//!
//! Construct with [`Driver::builder`]. `data_dir` is required; the directory
//! is created if it does not exist. `memtable_capacity` defaults to `10_000`.
//!
//! All mutating methods take `&mut self`. Reads also take `&mut self`.
//!
//! Opening a `Driver` always starts with an empty memtable and offset `0`.
//! Existing SSTables in `data_dir` are left on disk and ignored. The
//! write-ahead log is not wired in yet, so unflushed memtable contents are
//! lost if the process exits before a flush.
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;
use std::{fs, fs::File};

use crate::memtable::MemTable;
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
    data_dir: PathBuf,
    offset: usize,
}

#[bon]
impl Driver {
    /// Opens a driver rooted at `data_dir`.
    ///
    /// The returned driver starts empty: it does not load existing `.sst`
    /// files from that directory.
    #[builder]
    pub fn new(
        #[builder(default = 10_000)] memtable_capacity: usize,
        data_dir: PathBuf,
    ) -> Result<Self, Error> {
        let mem_table = MemTable::builder().capacity(memtable_capacity).build();

        fs::create_dir_all(&data_dir)?;

        Ok(Self {
            master: mem_table,
            data_dir,
            offset: 0,
        })
    }

    /// Inserts or overwrites `key` with `value`.
    ///
    /// The put is applied to the memtable immediately. If the memtable is
    /// then at capacity, this flushes it to the next SSTable file before
    /// returning.
    pub async fn write(&mut self, key: String, value: u32) -> Result<(), Error> {
        self.master.put(key, value);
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
        self.master.delete(key);
        if self.master.at_capacity() {
            self.flush_table().await?;
        }
        Ok(())
    }

    pub async fn flush_table(&mut self) -> Result<(), Error> {
        let sst = SSTable::from(&self.master);
        self.master.clear();

        let bytes = sst.into_bytes()?;
        let path = self.sst_path(self.offset);
        let mut file = File::create(path)?;
        file.write_all(&bytes)?;

        self.offset += 1;
        self.master.clear();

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
                for i in (0..self.offset).rev() {
                    let entries = self.read_sst(i)?;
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

    fn sst_path(&self, i: usize) -> PathBuf {
        let mut sst_file = self.data_dir.clone();
        sst_file.push(format!("{}.sst", i));

        sst_file
    }

    fn read_sst(&self, i: usize) -> Result<Vec<Entry>, Error> {
        let ss_path = self.sst_path(i);

        let bytes = fs::read(&ss_path)?;
        Ok(SSTable::from_bytes(bytes)?.entries)
    }
}
