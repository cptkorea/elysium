use crate::memtable::MemTable;
use crate::{Entry, Error, codec};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
pub(crate) struct SSTable {
    pub(crate) entries: Vec<Entry>,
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
