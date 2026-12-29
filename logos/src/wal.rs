//! # Write-Ahead Log (WAL)
//!
//! The WAL provides crash recovery for the [`MemTable`](crate::memtable::MemTable).
//! Every mutation is serialized and appended to a sequential log file on
//! disk *before* it is applied to the in-memory MemTable. On startup after
//! a crash, the WAL is replayed to reconstruct the MemTable to its
//! pre-crash state.
use crate::{Entry, Error, codec};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

pub struct WriteAheadLog {
    file: File,
    /// The length of the WAL up to the last complete record in bytes
    len: u64,
}

// Alias the common Entry datatype as a record to store in the WAL
type WalRecord = Entry;

/// The result of replaying a WAL file with [`WriteAheadLog::recover`].
#[derive(Debug, Default)]
pub struct WalRecovery {
    /// Every complete, decodable record, in the order it was appended.
    pub records: Vec<WalRecord>,
    /// Byte length of the prefix of the file holding `records`.
    ///
    /// Equals the file length when the log ended cleanly. When it is
    /// shorter, the bytes after it are a torn or corrupt tail and must be
    /// truncated (`File::set_len(valid_len)`) before reappending. Otherwise
    /// new records will be written after the garbage and will be lost on
    /// subsequent recovery.
    pub valid_len: u64,
}

impl WriteAheadLog {
    /// Creates a new, empty WAL file at `path`.
    pub fn create(path: &Path) -> Result<Self, Error> {
        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(path)?;

        // The fsync system call on Linux systems flushes the file to disk but
        // does not flush the parent directory's entry mapping file_name -> inode
        if let Some(dir) = path.parent() {
            File::open(dir)?.sync_all()?;
        }

        Ok(Self { file, len: 0 })
    }

    /// Reopens an existing WAL for appending after replaying it.
    ///
    /// The file on disk is truncated to valid_len bytes to prevent writing
    /// new records after a torn or corrupt segment.
    pub fn reopen(path: &Path) -> Result<(Self, Vec<WalRecord>), Error> {
        let WalRecovery { records, valid_len } = Self::recover(path)?;
        let file = OpenOptions::new().append(true).open(&path)?;

        if file.metadata()?.len() != valid_len {
            file.set_len(valid_len)?;
            file.sync_all()?;
        }

        Ok((
            Self {
                file,
                len: valid_len,
            },
            records,
        ))
    }

    /// Serializes a [`WalRecord`] and appends it to the log.
    ///
    /// The record is written as a 4-byte little-endian length prefix
    /// followed by the encoded payload, then fsynced before returning.
    pub fn append(&mut self, record: &WalRecord) -> Result<(), Error> {
        let payload = codec::encode(record)?;

        let mut buf = Vec::with_capacity(4 + payload.len());
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&payload);

        // TODO: write_all and sync_data failures should poison the WAL
        // and subsequent writes should be blocked
        if let Err(e) = self.file.write_all(&buf) {
            self.file.set_len(self.len)?;
            return Err(e.into());
        }
        self.file.sync_data()?;

        self.len += buf.len() as u64;

        Ok(())
    }

    /// Reads the WAL file at `path`, returning all valid records and the
    /// byte length they occupy.
    ///
    /// Records are read sequentially from the start of the file. If the
    /// file ends with a partially-written or undecodable record (e.g. due
    /// to a crash mid-write), reading stops there and a warning is logged.
    ///
    /// All complete records before it are still returned, and
    /// [`WalRecovery::valid_len`] marks where the damaged tail begins.
    pub fn recover(path: &Path) -> Result<WalRecovery, Error> {
        let bytes = fs::read(path)?;
        let mut records = Vec::new();
        let mut pos = 0;

        // Each record is [4-byte LE length][payload]. Stop at the first torn
        // or corrupt record.
        while pos < bytes.len() {
            let Some(len_buf) = bytes.get(pos..pos + 4) else {
                tracing::warn!(path = %path.display(), valid_len = pos, "discarding torn WAL length prefix");
                break;
            };
            let len = u32::from_le_bytes(len_buf.try_into().unwrap()) as usize;
            let Some(payload) = bytes.get(pos + 4..pos + 4 + len) else {
                tracing::warn!(path = %path.display(), valid_len = pos, len, "discarding torn WAL record");
                break;
            };
            let Ok(record) = codec::decode::<WalRecord>(payload) else {
                tracing::warn!(path = %path.display(), valid_len = pos, len, "discarding corrupt WAL record");
                break;
            };
            records.push(record);
            pos += 4 + len;
        }

        Ok(WalRecovery {
            records,
            valid_len: pos as u64,
        })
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
        fs::metadata(path).unwrap().len()
    }

    /// Writes a WAL containing a single `put("good", 1)` record and returns
    /// the file length at that point, i.e. the expected `valid_len`.
    fn write_one_good_record(path: &Path) -> u64 {
        let mut wal = WriteAheadLog::create(path).unwrap();
        wal.append(&put("good", 1)).unwrap();
        file_len(path)
    }

    #[test]
    fn append_and_recover() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        {
            let mut wal = WriteAheadLog::create(&path).unwrap();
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

        assert!(WriteAheadLog::recover(&path).is_err());
    }

    #[test]
    fn recover_torn_first_record() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        // A crash during the very first append leaves only part of the
        // length prefix on disk.
        fs::write(&path, [0x08, 0x00]).unwrap();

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
    fn recover_empty_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        WriteAheadLog::create(&path).unwrap();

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
    fn reopen_clean_log() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        {
            let mut wal = WriteAheadLog::create(&path).unwrap();
            wal.append(&put("k1", 1)).unwrap();
            wal.append(&del("k2")).unwrap();
        }
        let len_before = file_len(&path);

        let (mut wal, records) = WriteAheadLog::reopen(&path).unwrap();
        assert_eq!(records, vec![put("k1", 1), del("k2")]);
        assert_eq!(wal.len, len_before);
        assert_eq!(file_len(&path), len_before);

        wal.append(&put("k3", 3)).unwrap();
        assert_eq!(wal.len, file_len(&path));
        drop(wal);

        let recovery = WriteAheadLog::recover(&path).unwrap();
        assert_eq!(
            recovery.records,
            vec![put("k1", 1), del("k2"), put("k3", 3)]
        );
        assert_eq!(recovery.valid_len, file_len(&path));
    }

    #[test]
    fn reopen_truncates_torn_tail() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");

        let good_len = write_one_good_record(&path);
        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(&100u32.to_le_bytes()).unwrap();
            file.write_all(b"short").unwrap();
        }

        let (mut wal, records) = WriteAheadLog::reopen(&path).unwrap();
        assert_eq!(records, vec![put("good", 1)]);
        assert_eq!(wal.len, good_len);
        assert_eq!(file_len(&path), good_len);

        // Without the truncation, this record would land after the torn
        // bytes and be lost on the next recovery.
        wal.append(&put("after", 2)).unwrap();
        drop(wal);

        let recovery = WriteAheadLog::recover(&path).unwrap();
        assert_eq!(recovery.records, vec![put("good", 1), put("after", 2)]);
        assert_eq!(recovery.valid_len, file_len(&path));
    }

    #[test]
    fn reopen_missing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nonexistent.wal");

        assert!(WriteAheadLog::reopen(&path).is_err());
    }

    #[test]
    fn large_key() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");
        let big_key = "k".repeat(1_000_000);

        {
            let mut wal = WriteAheadLog::create(&path).unwrap();
            wal.append(&put(&big_key, 42)).unwrap();
        }

        let recovery = WriteAheadLog::recover(&path).unwrap();
        assert_eq!(recovery.records, vec![put(&big_key, 42)]);
        assert_eq!(recovery.valid_len, file_len(&path));
    }
}
