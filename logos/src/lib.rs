use thiserror::Error;

pub mod driver;
pub mod memtable;
// #[path = "sorted-store.rs"]
// pub mod sorted_store;

#[derive(Debug, Error)]
pub enum Error {
    #[error("bincode error")]
    BincodeError,
    #[error("i/o error")]
    IoError(#[from] std::io::Error),
    #[error("memtable full")]
    MemTableFull,
}
