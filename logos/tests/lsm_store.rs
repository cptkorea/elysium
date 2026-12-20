#[cfg(test)]
mod memtable_conformance {
    use logos::driver::Driver;
    use tempfile::TempDir;

    /// Opens a `Driver` in a fresh temporary directory. The `TempDir` must be
    /// kept alive for the test's duration; dropping it deletes the directory.
    fn open_driver(capacity: Option<usize>) -> (TempDir, Driver) {
        let dir = TempDir::new().expect("failed to create temp dir");
        let driver = Driver::builder()
            .data_dir(dir.path().to_path_buf())
            .maybe_memtable_capacity(capacity)
            .build()
            .expect("failed to open driver");
        (dir, driver)
    }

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
