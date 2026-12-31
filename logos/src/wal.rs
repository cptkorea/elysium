//! # Write-Ahead Log (WAL)
//!
//! The WAL provides crash recovery for the [`MemTable`](crate::memtable::MemTable).
//! Every mutation is serialized and appended to a sequential log file on
//! disk *before* it is applied to the in-memory MemTable. On startup after
//! a crash, the WAL is replayed to reconstruct the MemTable to its
//! pre-crash state.
use crate::{Entry, Error, FileId, codec};
use std::fs::File;
use std::io::{Read, Write};

pub struct WriteAheadLog {
    pub(crate) id: FileId,
    file: File,
    /// The length of the WAL up to the last complete record in bytes
    pub(crate) len: u64,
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
    /// Starts a new log in `file`, which must be empty and open for appending.
    pub fn new(id: FileId, file: File) -> Self {
        Self { id, file, len: 0 }
    }

    /// Replays the log in `file`, then continues appending to it.
    ///
    /// `file` must be positioned at its start and open for reading and
    /// appending. It is truncated to valid_len bytes to prevent writing new
    /// records after a torn or corrupt segment.
    pub fn reopen(id: FileId, mut file: File) -> Result<(Self, Vec<WalRecord>), Error> {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let WalRecovery { records, valid_len } = Self::recover(&bytes);

        if bytes.len() as u64 != valid_len {
            file.set_len(valid_len)?;
            file.sync_all()?;
        }

        Ok((
            Self {
                id,
                file,
                len: valid_len,
            },
            records,
        ))
    }

    /// Serializes a [`WalRecord`] and appends it to the log, fsyncing before
    /// returning.
    pub fn append(&mut self, record: &WalRecord) -> Result<(), Error> {
        let buf = encode_record(record)?;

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

    /// Decodes the contents of a WAL file, returning all valid records and
    /// the byte length they occupy.
    ///
    /// Records are read sequentially from the start of `bytes`. If they
    /// end with a partially-written or undecodable record (e.g. due to a
    /// crash mid-write), reading stops there and a warning is logged.
    ///
    /// All complete records before it are still returned, and
    /// [`WalRecovery::valid_len`] marks where the damaged tail begins.
    pub fn recover(bytes: &[u8]) -> WalRecovery {
        let mut records = Vec::new();
        let mut pos = 0;

        // Each record is [4-byte LE length][payload]. Stop at the first torn
        // or corrupt record.
        while pos < bytes.len() {
            let Some(len_buf) = bytes.get(pos..pos + 4) else {
                tracing::warn!(valid_len = pos, "discarding torn WAL length prefix");
                break;
            };
            let len = u32::from_le_bytes(len_buf.try_into().unwrap()) as usize;
            let Some(payload) = bytes.get(pos + 4..pos + 4 + len) else {
                tracing::warn!(valid_len = pos, len, "discarding torn WAL record");
                break;
            };
            let Ok(record) = codec::decode::<WalRecord>(payload) else {
                tracing::warn!(valid_len = pos, len, "discarding corrupt WAL record");
                break;
            };
            records.push(record);
            pos += 4 + len;
        }

        WalRecovery {
            records,
            valid_len: pos as u64,
        }
    }
}

/// Encodes `record` as it appears in the log: a 4-byte little-endian length
/// prefix followed by the encoded payload.
fn encode_record(record: &WalRecord) -> Result<Vec<u8>, Error> {
    let payload = codec::encode(record)?;

    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(&payload);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Value;
    use std::fs::{self, OpenOptions};
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    const WAL_ID: FileId = 0;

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

    /// Returns a temp directory and the path of a log inside it.
    fn temp_log() -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wal.log");
        (dir, path)
    }

    /// Opens `path` for reading and appending, creating it if needed.
    fn open(path: &Path) -> File {
        OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)
            .unwrap()
    }

    /// Asserts that `tail` is discarded when it follows a complete record.
    fn assert_tail_discarded(tail: &[u8]) {
        let good = encode_record(&put("good", 1)).unwrap();
        let bytes = [&good[..], tail].concat();

        let recovery = WriteAheadLog::recover(&bytes);
        assert_eq!(recovery.records, vec![put("good", 1)]);
        assert_eq!(recovery.valid_len, good.len() as u64);
    }

    #[test]
    fn append_and_recover() {
        let (_dir, path) = temp_log();

        let mut wal = WriteAheadLog::new(WAL_ID, open(&path));
        wal.append(&put("k1", 1)).unwrap();
        wal.append(&del("k2")).unwrap();
        wal.append(&put("k3", 3)).unwrap();

        let bytes = fs::read(&path).unwrap();
        let recovery = WriteAheadLog::recover(&bytes);
        assert_eq!(
            recovery.records,
            vec![put("k1", 1), del("k2"), put("k3", 3)]
        );
        assert_eq!(recovery.valid_len, bytes.len() as u64);
        assert_eq!(wal.len, bytes.len() as u64);
    }

    #[test]
    fn recover_empty() {
        let recovery = WriteAheadLog::recover(&[]);
        assert!(recovery.records.is_empty());
        assert_eq!(recovery.valid_len, 0);
    }

    #[test]
    fn recover_torn_first_record() {
        // A crash during the very first append leaves only part of the
        // length prefix on disk.
        let recovery = WriteAheadLog::recover(&[0x08, 0x00]);
        assert!(recovery.records.is_empty());
        assert_eq!(recovery.valid_len, 0);
    }

    #[test]
    fn recover_truncated_record() {
        // The length prefix promises more bytes than follow it.
        assert_tail_discarded(&[&100u32.to_le_bytes()[..], b"short"].concat());
    }

    #[test]
    fn recover_truncated_length_prefix() {
        // Only 2 of the 4 length-prefix bytes.
        assert_tail_discarded(&[0x10, 0x00]);
    }

    #[test]
    fn recover_corrupt_payload() {
        // A valid length prefix followed by garbage that bincode cannot
        // deserialize.
        let garbage = b"this is not valid bincode data!!";
        assert_tail_discarded(&[&(garbage.len() as u32).to_le_bytes()[..], garbage].concat());
    }

    #[test]
    fn recover_large_key() {
        let record = put(&"k".repeat(1_000_000), 42);
        let bytes = encode_record(&record).unwrap();

        let recovery = WriteAheadLog::recover(&bytes);
        assert_eq!(recovery.records, vec![record]);
        assert_eq!(recovery.valid_len, bytes.len() as u64);
    }

    #[test]
    fn reopen_clean_log() {
        let (_dir, path) = temp_log();
        {
            let mut wal = WriteAheadLog::new(WAL_ID, open(&path));
            wal.append(&put("k1", 1)).unwrap();
            wal.append(&del("k2")).unwrap();
        }
        let before = fs::read(&path).unwrap();

        let (mut wal, records) = WriteAheadLog::reopen(WAL_ID, open(&path)).unwrap();
        assert_eq!(records, vec![put("k1", 1), del("k2")]);
        assert_eq!(wal.len, before.len() as u64);
        assert_eq!(fs::read(&path).unwrap(), before);

        wal.append(&put("k3", 3)).unwrap();

        let bytes = fs::read(&path).unwrap();
        assert_eq!(wal.len, bytes.len() as u64);
        let recovery = WriteAheadLog::recover(&bytes);
        assert_eq!(
            recovery.records,
            vec![put("k1", 1), del("k2"), put("k3", 3)]
        );
        assert_eq!(recovery.valid_len, bytes.len() as u64);
    }

    #[test]
    fn reopen_truncates_torn_tail() {
        let (_dir, path) = temp_log();
        let good = encode_record(&put("good", 1)).unwrap();
        let torn = [&good[..], &100u32.to_le_bytes(), b"short"].concat();
        fs::write(&path, torn).unwrap();

        let (mut wal, records) = WriteAheadLog::reopen(WAL_ID, open(&path)).unwrap();
        assert_eq!(records, vec![put("good", 1)]);
        assert_eq!(wal.len, good.len() as u64);
        assert_eq!(fs::read(&path).unwrap(), good);

        // Without the truncation, this record would land after the torn
        // bytes and be lost on the next recovery.
        wal.append(&put("after", 2)).unwrap();

        let bytes = fs::read(&path).unwrap();
        let recovery = WriteAheadLog::recover(&bytes);
        assert_eq!(recovery.records, vec![put("good", 1), put("after", 2)]);
        assert_eq!(recovery.valid_len, bytes.len() as u64);
    }
}
