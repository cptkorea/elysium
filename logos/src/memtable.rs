use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const DEFAULT_CAPACITY: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Entry {
    pub key: String,
    pub value: u32,
}

pub struct MemTable {
    items: BTreeMap<String, u32>,
    capacity: usize,
}

impl MemTable {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            items: BTreeMap::new(),
            capacity,
        }
    }

    pub fn with_store(capacity: usize, store: BTreeMap<String, u32>) -> Self {
        Self {
            items: store,
            capacity,
        }
    }

    pub fn write(&mut self, key: String, value: u32) {
        self.items.insert(key, value);
    }

    pub fn read(&self, key: &str) -> Option<&u32> {
        self.items.get(key)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn at_capacity(&self) -> bool {
        self.len() >= self.capacity
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &u32)> {
        self.items.iter()
    }
}

impl MemTable {
    pub fn items(&self) -> Vec<Entry> {
        self.items
            .iter()
            .map(|(k, v)| Entry {
                key: k.to_owned(),
                value: v.to_owned(),
            })
            .collect()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn write(m: &mut MemTable, key: &str, value: u32) {
        m.write(String::from(key), value);
    }

    #[test]
    fn simple_read_write() {
        let mut m: MemTable = MemTable::new();
        write(&mut m, "apple", 1);
        write(&mut m, "banana", 2);
        write(&mut m, "cactus", 3);

        assert_eq!(Some(&1), m.read("apple"));
        assert_eq!(Some(&2), m.read("banana"));
        assert_eq!(Some(&3), m.read("cactus"));
        assert_eq!(None, m.read("dummy"));

        write(&mut m, "apple", 5);
        assert_eq!(Some(&5), m.read("apple"));
        assert_eq!(Some(&2), m.read("banana"));
        assert_eq!(Some(&3), m.read("cactus"));
        assert_eq!(None, m.read("dummy"));
    }

    #[test]
    fn items() {
        let mut m: MemTable = MemTable::new();
        write(&mut m, "apple", 1);
        write(&mut m, "banana", 2);
        write(&mut m, "cactus", 3);
        write(&mut m, "apple", 5);

        let items = m.items();
        assert_eq!(
            items,
            vec![
                Entry {
                    key: String::from("apple"),
                    value: 5
                },
                Entry {
                    key: String::from("banana"),
                    value: 2
                },
                Entry {
                    key: String::from("cactus"),
                    value: 3
                },
            ]
        )
    }
}
