use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;
use std::{fs, fs::File};

use crate::Error;
use crate::memtable::{Entry, MemTable, Value};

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
        bincode::serialize(self).map_err(|_| Error::BincodeError)
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        bincode::deserialize(&bytes).map_err(|_| Error::BincodeError)
    }
}

pub struct Driver {
    master: MemTable,
    data_dir: PathBuf,
    offset: usize,
}

#[bon]
impl Driver {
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

    pub async fn write(&mut self, key: String, value: u32) -> Result<(), Error> {
        self.master.put(key, value);
        if self.master.at_capacity() {
            self.flush_table().await?;
        }
        Ok(())
    }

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
