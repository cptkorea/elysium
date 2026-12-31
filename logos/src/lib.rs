use serde::{Deserialize, Serialize};
use thiserror::Error;

mod codec;
pub mod driver;
mod layout;
mod manifest;
pub mod memtable;
mod table;
mod wal;
// #[path = "sorted-store.rs"]
// pub mod sorted_store;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Entry {
    pub key: String,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub enum Value {
    Put(u32),
    Delete,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("startup error")]
    StartupError,
    #[error("bincode error")]
    BincodeError,
    #[error("i/o error")]
    IoError(#[from] std::io::Error),
    #[error("memtable full")]
    MemTableFull,
}

/// File number shared by a memtable's WAL (`{file_id}.wal`) and the SSTable it is
/// flushed to (`{file_id}.sst`). Allocated in increasing order.
pub(crate) type FileId = u64;
