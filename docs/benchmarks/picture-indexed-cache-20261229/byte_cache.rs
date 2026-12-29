use std::collections::VecDeque;

/// Least-recently-used storage with independent byte and entry limits.
/// The caller supplies decoded allocation sizes and validates its source
/// identity before using a cache hit.
pub struct ByteCache<T> {
    budget: usize,
    max_entries: usize,
    bytes: usize,
    entries: VecDeque<(T, usize)>,
}

impl<T> ByteCache<T> {
    pub fn new(budget: usize, max_entries: usize) -> Self {
        Self {
            budget,
            max_entries,
            bytes: 0,
            entries: VecDeque::new(),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().map(|(value, _)| value)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn can_hold(&self, bytes: usize) -> bool {
        self.max_entries > 0 && bytes <= self.budget
    }

    pub fn insert(&mut self, value: T, bytes: usize) -> bool {
        if !self.can_hold(bytes) {
            return false;
        }
        while self.bytes > self.budget - bytes || self.entries.len() >= self.max_entries {
            let (_, old) = self
                .entries
                .pop_front()
                .expect("overfull cache has an entry");
            self.bytes -= old;
        }
        self.entries.push_back((value, bytes));
        self.bytes += bytes;
        true
    }

    pub fn touch(&mut self, index: usize) -> Option<&T> {
        let entry = self.entries.remove(index)?;
        self.entries.push_back(entry);
        self.entries.back().map(|(value, _)| value)
    }

    pub fn remove(&mut self, index: usize) -> Option<T> {
        let (value, bytes) = self.entries.remove(index)?;
        self.bytes -= bytes;
        Some(value)
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&T) -> bool) {
        self.entries.retain(|(value, bytes)| {
            let retained = keep(value);
            if !retained {
                self.bytes -= bytes;
            }
            retained
        });
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::ByteCache;

    #[test]
    fn limits_eviction_touch_and_accounting() {
        let mut cache = ByteCache::new(12, 3);
        assert!(cache.insert("old", 3));
        assert!(cache.insert("new", 4));
        assert_eq!(cache.touch(0), Some(&"old"));
        assert!(cache.insert("large", 8));
        assert_eq!(cache.iter().copied().collect::<Vec<_>>(), ["old", "large"]);
        assert!(!cache.insert("oversized", usize::MAX));
        assert_eq!(cache.bytes(), 11);
        assert!(cache.insert("empty", 0));
        assert!(cache.insert("another", 1));
        assert_eq!(
            cache.iter().copied().collect::<Vec<_>>(),
            ["large", "empty", "another"]
        );
        assert_eq!(cache.bytes(), 9);
        cache.retain(|value| *value != "large");
        assert_eq!(cache.remove(1), Some("another"));
        assert_eq!(cache.bytes(), 0);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.bytes(), 0);
        assert!(!ByteCache::new(0, 0).insert((), 0));
    }
}
