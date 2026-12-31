use logos::Error;
use logos::driver::Driver;
use std::path::Path;
use tempfile::TempDir;

/// Opens a `Driver` on an existing data directory, running recovery.
fn open_at(dir: &Path, capacity: Option<usize>) -> Driver {
    Driver::builder()
        .data_dir(dir)
        .maybe_memtable_capacity(capacity)
        .build()
        .expect("failed to open driver")
}

/// Opens a `Driver` in a fresh temporary directory. The `TempDir` must be
/// kept alive for the test's duration; dropping it deletes the directory.
fn open_driver(capacity: Option<usize>) -> (TempDir, Driver) {
    let dir = TempDir::new().expect("failed to create temp dir");
    let driver = open_at(dir.path(), capacity);
    (dir, driver)
}

#[cfg(test)]
mod memtable_conformance {
    use super::*;

    #[tokio::test]
    async fn write_then_read() {
        let (_dir, mut d) = open_driver(None);
        let key_values = [("apple", 1), ("banana", 2), ("cherry", 3)];

        for &(key, value) in key_values.iter() {
            let res = d.write(key.into(), value).await;
            assert!(res.is_ok());
        }

        for &(key, expected) in key_values.iter() {
            let res = d.read(key).await.expect("driver failed to read key");
            assert_eq!(expected, res.unwrap());
        }
    }

    #[tokio::test]
    async fn write_then_delete() {
        let (_dir, mut d) = open_driver(Some(2)); // use a small capacity to test deletions are durable
        let key_values = [("apple", 1), ("banana", 2), ("cherry", 3)];

        for &(key, value) in key_values.iter() {
            let res = d.write(key.into(), value).await;
            assert!(res.is_ok());
        }

        for &(key, _) in key_values.iter() {
            d.delete(key.into())
                .await
                .expect("driver failed to read key");

            let v = d.read(key).await.expect("failed to read key");
            assert!(v.is_none());
        }
    }

    #[tokio::test]
    async fn delete_survives_flush() {
        let (_dir, mut d) = open_driver(None);
        d.write("apple".into(), 1).await.unwrap();
        d.flush_table().await.unwrap();
        d.delete("apple".into()).await.unwrap();
        d.flush_table().await.unwrap(); // 1.sst: apple = Delete
        // MemTable is empty, so this read must find the tombstone in 1.sst
        // and stop before reaching the older value in 0.sst.
        assert_eq!(d.read("apple").await.unwrap(), None);
    }

    #[tokio::test]
    async fn overwrite() {
        let (_dir, mut d) = open_driver(None);
        d.write("apple".into(), 1)
            .await
            .expect("failed to write apple, 1");
        d.write("apple".into(), 5)
            .await
            .expect("failed to write apple, 5");

        let v = d.read("apple").await.expect("failed to read key=apple");
        assert_eq!(v, Some(5));
    }

    #[tokio::test]
    async fn read_miss() {
        let (_dir, mut d) = open_driver(None);
        d.write("apple".into(), 1)
            .await
            .expect("failed to write apple, 1");

        let v = d.read("ghost").await.expect("failed to read key=ghost");
        assert_eq!(v, None);
    }

    #[tokio::test]
    async fn capacity_test() {
        let capacity: u32 = 10;
        let (_dir, mut d) = open_driver(Some(capacity as usize));

        for i in 1..=(capacity + 1) {
            let key = format!("k{i}");
            let res = d.write(key.clone(), i).await;
            assert!(res.is_ok(), "failed to write {} to database", &key);
        }

        for i in 1..=(capacity + 1) {
            let key = format!("k{i}");
            let v = d.read(&key).await.expect("failed to read key");
            assert_eq!(i, v.expect("value missing after read"));
        }
    }

    // mod skiplist {
    //     use super::*;
    //     use elysium_common::skiplist::SkipList;

    //     fn make() -> MemTable<String, u32, SkipList<String, u32>> {
    //         MemTable::with_store(5, SkipList::new())
    //     }

    //     #[test]
    //     fn test_write_then_read() {
    //         write_then_read(make());
    //     }
    //     #[test]
    //     fn test_overwrite() {
    //         overwrite(make());
    //     }
    //     #[test]
    //     fn test_read_miss() {
    //         read_miss(make());
    //     }
    //     #[test]
    //     fn test_items_sorted() {
    //         items_sorted(make());
    //     }
    //     #[test]
    //     fn test_capacity_tracking() {
    //         capacity_tracking(make());
    //     }
    //     #[test]
    //     fn test_clear_resets() {
    //         clear_resets(make());
    //     }
    // }
}

/// Restart and crash-recovery tests. Dropping a `Driver` stands in for a
/// crash: every append is fsynced, so nothing acknowledged is lost on drop.
///
/// Crash states are built by editing the data directory directly, so these
/// tests rely on the on-disk naming scheme (`{file_id:06}.wal`, `.sst`, `.sst.tmp`).
#[cfg(test)]
mod recovery {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    #[tokio::test]
    async fn unflushed_writes_survive_restart() {
        let dir = TempDir::new().unwrap();
        {
            let mut d = open_at(dir.path(), None);
            d.write("apple".into(), 1).await.unwrap();
            d.write("banana".into(), 2).await.unwrap();
            d.write("banana".into(), 3).await.unwrap();
        }

        let mut d = open_at(dir.path(), None);
        assert_eq!(d.read("apple").await.unwrap(), Some(1));
        assert_eq!(d.read("banana").await.unwrap(), Some(3));
    }

    #[tokio::test]
    async fn delete_in_wal_survives_restart() {
        let dir = TempDir::new().unwrap();
        {
            let mut d = open_at(dir.path(), None);
            d.write("apple".into(), 1).await.unwrap();
            d.flush_table().await.unwrap(); // 000000.sst: apple = 1
            d.delete("apple".into()).await.unwrap(); // tombstone only in the WAL
        }

        let mut d = open_at(dir.path(), None);
        assert_eq!(d.read("apple").await.unwrap(), None);
    }

    #[tokio::test]
    async fn flushed_data_survives_restart_and_file_ids_continue() {
        let dir = TempDir::new().unwrap();
        {
            // Capacity 2: k1..k4 flush to two SSTables, k5 stays in the WAL.
            let mut d = open_at(dir.path(), Some(2));
            for i in 1..=5 {
                d.write(format!("k{i}"), i).await.unwrap();
            }
        }
        {
            // k6 fills the recovered memtable and forces a flush at the
            // recovered file ID, which must not clobber an existing SSTable.
            let mut d = open_at(dir.path(), Some(2));
            d.write("k6".into(), 6).await.unwrap();
        }

        let mut d = open_at(dir.path(), Some(2));
        for i in 1..=6 {
            assert_eq!(d.read(&format!("k{i}")).await.unwrap(), Some(i), "k{i}");
        }
    }

    #[tokio::test]
    async fn torn_wal_tail_is_discarded() {
        let dir = TempDir::new().unwrap();
        {
            let mut d = open_at(dir.path(), None);
            d.write("apple".into(), 1).await.unwrap();
            d.write("banana".into(), 2).await.unwrap();
        }

        // A crash mid-append leaves a length prefix with a short payload.
        {
            let mut wal = OpenOptions::new()
                .append(true)
                .open(dir.path().join("000000.wal"))
                .unwrap();
            wal.write_all(&100u32.to_le_bytes()).unwrap();
            wal.write_all(b"short").unwrap();
        }

        {
            let mut d = open_at(dir.path(), None);
            assert_eq!(d.read("apple").await.unwrap(), Some(1));
            assert_eq!(d.read("banana").await.unwrap(), Some(2));
            // Must land after the truncated tail, not after the garbage.
            d.write("cherry".into(), 3).await.unwrap();
        }

        let mut d = open_at(dir.path(), None);
        assert_eq!(d.read("apple").await.unwrap(), Some(1));
        assert_eq!(d.read("banana").await.unwrap(), Some(2));
        assert_eq!(d.read("cherry").await.unwrap(), Some(3));
    }

    /// Crash after a flush's rename but before the old WAL was deleted.
    #[tokio::test]
    async fn stale_wal_is_deleted_not_replayed() {
        let dir = TempDir::new().unwrap();
        let wal0 = dir.path().join("000000.wal");
        let saved_wal0;
        {
            let mut d = open_at(dir.path(), None);
            d.write("apple".into(), 1).await.unwrap();
            saved_wal0 = fs::read(&wal0).unwrap();
            d.flush_table().await.unwrap(); // 000000.sst, deletes 000000.wal
            d.write("apple".into(), 2).await.unwrap(); // 000001.wal
        }
        fs::write(&wal0, saved_wal0).unwrap();

        let mut d = open_at(dir.path(), None);
        assert!(!wal0.exists(), "stale WAL should be deleted");
        assert_eq!(d.read("apple").await.unwrap(), Some(2));
    }

    /// Crash during a flush, before the `.sst.tmp` was renamed into place.
    #[tokio::test]
    async fn leftover_sst_tmp_is_deleted() {
        let dir = TempDir::new().unwrap();
        {
            let mut d = open_at(dir.path(), None);
            d.write("apple".into(), 1).await.unwrap();
        }
        let tmp = dir.path().join("000007.sst.tmp");
        fs::write(&tmp, b"partial sstable").unwrap();

        let mut d = open_at(dir.path(), None);
        assert!(!tmp.exists(), "leftover .sst.tmp should be deleted");
        assert_eq!(d.read("apple").await.unwrap(), Some(1));
        d.write("banana".into(), 2).await.unwrap();
        assert_eq!(d.read("banana").await.unwrap(), Some(2));
    }

    /// Crash after a flush wrote the SSTable but before it saved the manifest.
    #[tokio::test]
    async fn crash_before_manifest_save_replays_wal() {
        let dir = TempDir::new().unwrap();
        let wal0 = dir.path().join("000000.wal");
        let manifest = dir.path().join("MANIFEST");
        {
            let mut d = open_at(dir.path(), None);
            d.write("apple".into(), 1).await.unwrap();
            let saved_wal0 = fs::read(&wal0).unwrap();
            let saved_manifest = fs::read(&manifest).unwrap();
            d.flush_table().await.unwrap();
            fs::write(&wal0, saved_wal0).unwrap();
            fs::write(&manifest, saved_manifest).unwrap();
        }
        fs::remove_file(dir.path().join("000001.wal")).unwrap();
        let mut d = open_at(dir.path(), None);
        assert_eq!(d.read("apple").await.unwrap(), Some(1));
        d.flush_table().await.unwrap(); // overwrites the leftover 000000.sst
        assert_eq!(d.read("apple").await.unwrap(), Some(1));
    }

    /// Crash after a flush saved the manifest but before it created the next WAL.
    #[tokio::test]
    async fn crash_before_next_wal_creates_it() {
        let dir = TempDir::new().unwrap();
        let wal0 = dir.path().join("000000.wal");
        let wal1 = dir.path().join("000001.wal");
        {
            let mut d = open_at(dir.path(), None);
            d.write("apple".into(), 1).await.unwrap();
            let saved_wal0 = fs::read(&wal0).unwrap();
            d.flush_table().await.unwrap();

            // Restore wal0 contents simulating crash before wal0 deletion
            fs::write(&wal0, saved_wal0).unwrap();
        }
        // Remove wal1 file that was created
        fs::remove_file(&wal1).unwrap();

        // Restore db from crashed state
        let mut d = open_at(dir.path(), None);
        assert!(!wal0.exists(), "flushed WAL should be deleted");
        assert!(wal1.exists(), "next WAL should be created");
        assert_eq!(d.read("apple").await.unwrap(), Some(1));
    }

    fn assert_layout_error(dir: &Path) {
        let result = Driver::builder().data_dir(dir).build();
        assert!(matches!(result, Err(Error::StartupError)));
    }

    #[tokio::test]
    async fn missing_manifest_is_an_error() {
        let dir = TempDir::new().unwrap();
        {
            let mut d = open_at(dir.path(), None);
            d.write("apple".into(), 1).await.unwrap();
            d.flush_table().await.unwrap();
        }
        fs::remove_file(dir.path().join("MANIFEST")).unwrap();
        assert_layout_error(dir.path()); // 000000.sst and 000001.wal
        fs::remove_file(dir.path().join("000001.wal")).unwrap();
        assert_layout_error(dir.path()); // only 000000.sst
    }

    #[tokio::test]
    async fn two_unflushed_wals_are_an_error() {
        let dir = TempDir::new().unwrap();
        let wal0 = dir.path().join("000000.wal");
        {
            let mut d = open_at(dir.path(), None);
            d.write("apple".into(), 1).await.unwrap();
        }
        let before = fs::read(&wal0).unwrap();
        fs::write(dir.path().join("000001.wal"), b"").unwrap();
        assert_layout_error(dir.path());
        assert_eq!(fs::read(&wal0).unwrap(), before, "data must be left alone");
    }
}
