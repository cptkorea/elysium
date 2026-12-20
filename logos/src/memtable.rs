use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use bon::bon;

const DEFAULT_CAPACITY: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Entry {
    pub key: String,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub enum Value {
    Put(u32),
    Delete,
}

pub struct MemTable {
    items: BTreeMap<String, Value>,
    capacity: usize,
}

#[bon]
impl MemTable {
    #[builder]
    pub fn new(#[builder(default=DEFAULT_CAPACITY)] capacity: usize) -> Self {
        Self {
            items: BTreeMap::new(),
            capacity,
        }
    }

    pub fn put(&mut self, key: String, value: u32) {
        self.items.insert(key, Value::Put(value));
    }

    pub fn delete(&mut self, key: String) {
        self.items.insert(key, Value::Delete);
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.items.get(key).map(|v| v.clone())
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
        self.items.iter().filter_map(|(k, v)| match v {
            Value::Put(v) => Some((k, v)),
            Value::Delete => None,
        })
    }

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
