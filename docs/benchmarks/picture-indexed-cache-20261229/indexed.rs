use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::Hash;

struct IndexedByteCache<K, V> {
    budget: usize,
    limit: usize,
    bytes: usize,
    next: u128,
    order: BTreeMap<u128, (K, V, usize)>,
    keys: HashMap<K, VecDeque<u128>>,
}

impl<K: Copy + Eq + Hash, V> IndexedByteCache<K, V> {
    fn new(budget: usize, limit: usize) -> Self {
        Self { budget, limit, bytes: 0, next: 0, order: BTreeMap::new(), keys: HashMap::new() }
    }

    fn get(&mut self, key: K) -> Option<&V> {
        // ByteCache returns the oldest matching entry, including when
        // concurrent reads previously populated the same version twice.
        let ids = self.keys.get_mut(&key)?;
        let entry = self.order.remove(&ids.pop_front().expect("key has an entry")).expect("entry exists");
        let serial = self.next;
        self.next += 1;
        ids.push_back(serial);
        self.order.insert(serial, entry);
        self.order.last_key_value().map(|(_, (_, value, _))| value)
    }

    fn insert(&mut self, key: K, value: V, bytes: usize) -> bool {
        if self.limit == 0 || bytes > self.budget {
            return false;
        }
        while self.bytes > self.budget - bytes || self.order.len() >= self.limit {
            let (serial, (old, _, old_bytes)) = self.order.pop_first().expect("overfull cache has an entry");
            self.bytes -= old_bytes;
            let ids = self.keys.get_mut(&old).expect("entry has a key");
            assert_eq!(ids.pop_front(), Some(serial));
            if ids.is_empty() {
                self.keys.remove(&old);
            }
        }
        let serial = self.next;
        self.next += 1;
        self.keys.entry(key).or_default().push_back(serial);
        self.order.insert(serial, (key, value, bytes));
        self.bytes += bytes;
        true
    }
}
