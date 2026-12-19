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

    pub fn get(&self, key: &str) -> Option<&u32> {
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
