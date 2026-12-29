//! # On-disk encoding
//!
//! Every byte that `logos` persists (WAL records and SSTables) share a
//! common format.
//!
//! The current format is bincode with variable-length integer encoding,
//! little-endian byte order, and trailing bytes rejected. Small integers
//! such as string lengths and enum variant tags take a single byte instead
//! of 8 and 4 bytes respectively.
//!
//! ## Record Format
//! Each record is written as:
//!
//! ```text
//! [4 bytes: payload length (little-endian u32)]
//! [N bytes: Entry encoded with crate::codec]
//! ```
//! The length prefix is a fixed 4 bytes so recovery can always tell a
//! complete record from one torn by a crash.

use bincode::Options;
use serde::{Serialize, de::DeserializeOwned};

use crate::Error;

fn options() -> impl Options {
    bincode::DefaultOptions::new()
}

/// Serializes `value` into the on-disk format.
pub(crate) fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, Error> {
    options().serialize(value).map_err(|_| Error::BincodeError)
}

/// Deserializes a value from the on-disk format.
///
/// Fails if `bytes` is malformed or contains bytes beyond the encoded value.
pub(crate) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Error> {
    options()
        .deserialize(bytes)
        .map_err(|_| Error::BincodeError)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Entry, Value};

    #[test]
    fn entry_layout() {
        let put = Entry {
            key: "apple".into(),
            value: Value::Put(42),
        };
        // [key len=5][b"apple"][variant 0 = Put][42]
        assert_eq!(
            encode(&put).unwrap(),
            [&[5u8][..], b"apple", &[0, 42]].concat()
        );

        let delete = Entry {
            key: "apple".into(),
            value: Value::Delete,
        };
        // [key len=5][b"apple"][variant 1 = Delete]
        assert_eq!(
            encode(&delete).unwrap(),
            [&[5u8][..], b"apple", &[1]].concat()
        );
    }

    #[test]
    fn roundtrip() {
        let entry = Entry {
            key: "k".repeat(300),
            value: Value::Put(u32::MAX),
        };
        let bytes = encode(&entry).unwrap();
        assert_eq!(decode::<Entry>(&bytes).unwrap(), entry);
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut bytes = encode(&Entry {
            key: "a".into(),
            value: Value::Delete,
        })
        .unwrap();
        bytes.push(0xFF);
        assert!(decode::<Entry>(&bytes).is_err());
    }
}
