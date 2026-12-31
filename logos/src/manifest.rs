use crate::{Error, codec};
use serde::{Deserialize, Serialize};

// TODO: Add format versions once db is live
// const FORMAT_VERSION: u8 = 1;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct Manifest {
    /// Next unused number, shared by WALs and SSTables.
    pub(crate) next_file_id: u64,
    /// WALs numbered below this are already flushed.
    pub(crate) min_wal: u64,
    /// Live tables, newest first. Order, not ID, defines recency.
    tables: Vec<TableMeta>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            next_file_id: 1,
            min_wal: 0,
            tables: Vec::new(),
        }
    }
}

impl Manifest {
    pub(crate) fn into_bytes(&self) -> Result<Vec<u8>, Error> {
        codec::encode(self)
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        codec::decode(bytes)
    }

    /// Live tables, sorted newest first.
    pub(crate) fn tables(&self) -> &[TableMeta] {
        &self.tables
    }

    /// Returns the manifest after a flush. WALs below `min_wal` are now obsolete.
    pub(crate) fn with_flush(&self, table: TableMeta, min_wal: u64) -> Self {
        let mut next = self.clone();
        next.tables.insert(0, table); // newest first
        next.min_wal = min_wal;
        next.next_file_id = next.next_file_id.max(min_wal + 1);
        next
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct TableMeta {
    pub(crate) id: u64,
    pub(crate) size_bytes: u64, // helps choose what to compact
    pub(crate) min_key: String, // lets reads skip tables
    pub(crate) max_key: String,
}

impl TableMeta {
    pub(crate) fn may_contain(&self, key: &str) -> bool {
        self.min_key.as_str() <= key && key <= self.max_key.as_str()
    }
}
