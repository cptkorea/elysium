//! # Write-Ahead Log (WAL)
//!
//! The WAL provides crash recovery for the [`MemTable`](crate::memtable::MemTable).
//! Every mutation is serialized and appended to a sequential log file on
//! disk *before* it is applied to the in-memory MemTable. On startup after
//! a crash, the WAL is replayed to reconstruct the MemTable to its
//! pre-crash state.
use crate::{Entry, Error, codec};
use std::fs::{File, OpenOptions, create_dir_all};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

pub struct WriteAheadLog {
    file: File,
    path: PathBuf,
}

// Alias the common Entry datatype as a record to store in the WAL
type WalRecord = Entry;

/// The result of replaying a WAL file with [`WriteAheadLog::recover`].
#[derive(Debug, Default)]
pub struct Recovery {
    /// Every complete, decodable record, in the order it was appended.
    pub records: Vec<WalRecord>,
    /// Byte length of the prefix of the file holding `records`.
    ///
    /// Equals the file length when the log ended cleanly. When it is
    /// shorter, the bytes after it are a torn or corrupt tail and must be
    /// truncated (`File::set_len(valid_len)`) before appending again;
    /// otherwise new records land after the garbage and are lost on the
    /// next recovery.
    pub valid_len: u64,
}

impl WriteAheadLog {
    /// Opens an existing WAL file or creates a new one at `path`.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, Error> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;

        Ok(Self { file, path })
    }

    /// Serializes a [`WalRecord`] and appends it to the log.
    ///
    /// The record is written as a 4-byte little-endian length prefix
    /// followed by the encoded payload, then fsynced before returning.
    pub fn append(&mut self, record: &WalRecord) -> Result<(), Error> {
        let payload = codec::encode(record)?;
        let len = (payload.len() as u32).to_le_bytes();
        self.file.write_all(&len)?;
        self.file.write_all(&payload)?;
        self.file.sync_data()?;

        Ok(())
    }

    /// Replays the WAL file at `path`, returning all valid records and the
    /// byte length they occupy.
    ///
    /// Records are read sequentially from the start of the file. If the
    /// file ends with a partially-written or undecodable record (e.g. due
    /// to a crash mid-write), reading stops there and a warning is logged.
    /// All complete records before it are still returned, and
    /// [`Recovery::valid_len`] marks where the damaged tail begins.
    ///
    /// Returns an empty [`Recovery`] if the file does not exist.
    pub fn recover(path: impl AsRef<Path>) -> Result<Recovery, Error> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Recovery::default());
        }

        let file = File::open(path)?;
        let mut reader = BufReader::new(file);
        let mut records = Vec::new();

        // Each record is [4-byte LE length][payload]. Stop at a clean EOF,
        // or at the first torn or corrupt record.
        let mut valid_len: u64 = 0;
        loop {
            // No more bytes left to read, exit loop ...
            if reader.fill_buf()?.is_empty() {
                break;
            }

            let mut len_buf = [0u8; 4];
            if let Err(e) = reader.read_exact(&mut len_buf) {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    tracing::warn!(path = %path.display(), valid_len, "discarding torn WAL length prefix");
                    break;
                }
                return Err(e.into());
            }

            let len = u32::from_le_bytes(len_buf) as usize;
            let mut payload = vec![0u8; len];

            if let Err(e) = reader.read_exact(&mut payload) {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    tracing::warn!(path = %path.display(), valid_len, len, "discarding torn WAL record");
                    break;
                }
                return Err(e.into());
            }

            match codec::decode::<WalRecord>(&payload) {
                Ok(record) => {
                    records.push(record);
                    valid_len += 4 + len as u64;
                }
                Err(_) => {
                    tracing::warn!(path = %path.display(), valid_len, len, "discarding corrupt WAL record");
                    break;
                }
            }
        }

        Ok(Recovery { records, valid_len })
    }

    /// Rotates the WAL by truncating the current file to zero length.
    ///
    /// Called after the MemTable has been successfully flushed to an
    /// SSTable on disk. Once the SSTable is durable, the WAL records
    /// that produced it are no longer needed for recovery.
    pub fn rotate(&mut self) -> Result<(), Error> {
        self.file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;

        self.file.sync_data()?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Value;
    use tempfile::TempDir;

    fn put(key: &str, value: u32) -> WalRecord {
        WalRecord {
            key: key.to_string(),
            value: Value::Put(value),
        }
    }

    fn del(key: &str) -> WalRecord {
        WalRecord {
            key: key.to_string(),
            value: Value::Delete,
        }
    }

    fn file_len(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().len()
    }

    /// Writes a WAL containing a single `put("good", 1)` record and returns
    /// the file length at that point, i.e. the expected `valid_len`.
    fn write_one_good_record(path: &Path) -> u64 {
        let mut wal = WriteAheadLog::open(path).unwrap();
        wal.append(&put("good", 1)).unwrap();
        file_len(path)
    }

    #[test]
    fn append_and_recover() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        {
            let mut wal = WriteAheadLog::open(&path).unwrap();
            wal.append(&put("k1", 1)).unwrap();
            wal.append(&del("k2")).unwrap();
            wal.append(&put("k3", 3)).unwrap();
        }

        let recovery = WriteAheadLog::recover(&path).unwrap();
        assert_eq!(
            recovery.records,
            vec![put("k1", 1), del("k2"), put("k3", 3)]
        );
        assert_eq!(recovery.valid_len, file_len(&path));
    }

    #[test]
    fn recover_missing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nonexistent.wal");

        let recovery = WriteAheadLog::recover(&path).unwrap();
        assert!(recovery.records.is_empty());
        assert_eq!(recovery.valid_len, 0);
    }

    #[test]
    fn recover_torn_first_record() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        // A crash during the very first append leaves only part of the
        // length prefix on disk.
        std::fs::write(&path, [0x08, 0x00]).unwrap();

        let recovery = WriteAheadLog::recover(&path).unwrap();
        assert!(recovery.records.is_empty());
        assert_eq!(recovery.valid_len, 0);
    }

    #[test]
    fn recover_truncated_record() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        let good_len = write_one_good_record(&path);

        // Append garbage bytes that look like a partial record.
        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(&100u32.to_le_bytes()).unwrap();
            file.write_all(b"short").unwrap();
        }

        let recovery = WriteAheadLog::recover(&path).unwrap();
        assert_eq!(recovery.records, vec![put("good", 1)]);
        assert_eq!(recovery.valid_len, good_len);
    }

    #[test]
    fn rotate_clears_log() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        let mut wal = WriteAheadLog::open(&path).unwrap();
        wal.append(&put("k", 1)).unwrap();

        wal.rotate().unwrap();

        let records = WriteAheadLog::recover(&path).unwrap().records;
        assert!(records.is_empty());
    }

    #[test]
    fn recover_empty_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        WriteAheadLog::open(&path).unwrap();

        let records = WriteAheadLog::recover(&path).unwrap().records;
        assert!(records.is_empty());
    }

    #[test]
    fn recover_truncated_length_prefix() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        let good_len = write_one_good_record(&path);

        // Append only 2 of the 4 length-prefix bytes.
        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(&[0x10, 0x00]).unwrap();
        }

        let recovery = WriteAheadLog::recover(&path).unwrap();
        assert_eq!(recovery.records, vec![put("good", 1)]);
        assert_eq!(recovery.valid_len, good_len);
    }

    #[test]
    fn recover_corrupt_payload() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        let good_len = write_one_good_record(&path);

        // Write a valid length prefix followed by garbage that bincode
        // cannot deserialize.
        {
            let garbage = b"this is not valid bincode data!!";
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(&(garbage.len() as u32).to_le_bytes())
                .unwrap();
            file.write_all(garbage).unwrap();
        }

        let recovery = WriteAheadLog::recover(&path).unwrap();
        assert_eq!(recovery.records, vec![put("good", 1)]);
        assert_eq!(recovery.valid_len, good_len);
    }

    #[test]
    fn append_after_rotate() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        let mut wal = WriteAheadLog::open(&path).unwrap();
        wal.append(&put("before", 1)).unwrap();

        wal.rotate().unwrap();

        wal.append(&put("after", 2)).unwrap();

        let records = WriteAheadLog::recover(&path).unwrap().records;
        assert_eq!(records, vec![put("after", 2)]);
    }

    #[test]
    fn large_key() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");
        let big_key = "k".repeat(1_000_000);

        {
            let mut wal = WriteAheadLog::open(&path).unwrap();
            wal.append(&put(&big_key, 42)).unwrap();
        }

        let recovery = WriteAheadLog::recover(&path).unwrap();
        assert_eq!(recovery.records, vec![put(&big_key, 42)]);
        assert_eq!(recovery.valid_len, file_len(&path));
    }
}
