use std::{collections::HashMap, hash::Hash};

struct Slot<K, V> {
    key: K,
    value: V,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
    key_next: Option<usize>,
}
/// Bounded keyed LRU with stable slot indices. Duplicate keys retain the
/// same oldest-match behavior as ByteCache, including concurrent insertions.
/// A slot is in exactly one global LRU position and one same-key chain.
pub(super) struct IndexedByteCache<K, V> {
    budget: usize,
    limit: usize,
    bytes: usize,
    len: usize,
    slots: Vec<Option<Slot<K, V>>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    keys: HashMap<K, (usize, usize)>,
}
impl<K: Copy + Eq + Hash, V> IndexedByteCache<K, V> {
    pub(super) fn new(budget: usize, limit: usize) -> Self {
        Self {
            budget,
            limit,
            bytes: 0,
            len: 0,
            slots: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            keys: HashMap::new(),
        }
    }
    fn slot(&self, i: usize) -> &Slot<K, V> {
        self.slots[i].as_ref().expect("live cache entry")
    }
    fn slot_mut(&mut self, i: usize) -> &mut Slot<K, V> {
        self.slots[i].as_mut().expect("live cache entry")
    }
    fn unlink(&mut self, i: usize) {
        let (prev, next) = (self.slot(i).prev, self.slot(i).next);
        if let Some(p) = prev {
            self.slot_mut(p).next = next
        } else {
            self.head = next
        }
        if let Some(n) = next {
            self.slot_mut(n).prev = prev
        } else {
            self.tail = prev
        }
    }
    fn append(&mut self, i: usize) {
        let tail = self.tail;
        let slot = self.slot_mut(i);
        slot.prev = tail;
        slot.next = None;
        if let Some(t) = tail {
            self.slot_mut(t).next = Some(i)
        } else {
            self.head = Some(i)
        }
        self.tail = Some(i);
    }
    pub(super) fn get(&mut self, key: K) -> Option<&V> {
        let i = match self.head {
            Some(i) if self.slot(i).key == key => i,
            _ => self.keys.get(&key)?.0,
        };
        // Unique key: index does not change when its slot moves.
        if let Some(next) = self.slot(i).key_next {
            let (first, last) = self.keys.get_mut(&key).expect("entry has a key");
            debug_assert_eq!(*first, i);
            *first = next;
            let last_id = *last;
            *last = i;
            self.slot_mut(last_id).key_next = Some(i);
            self.slot_mut(i).key_next = None;
        }
        if self.tail != Some(i) {
            self.unlink(i);
            self.append(i);
        }
        Some(&self.slot(i).value)
    }
    fn evict(&mut self) {
        let i = self.head.expect("overfull cache has an entry");
        self.unlink(i);
        let s = self.slots[i].take().expect("live cache entry");
        if let Some(next) = s.key_next {
            let (first, _) = self.keys.get_mut(&s.key).expect("entry has a key");
            debug_assert_eq!(*first, i);
            *first = next;
        } else {
            self.keys.remove(&s.key);
        }
        self.bytes -= s.bytes;
        self.len -= 1;
        self.free.push(i);
    }
    pub(super) fn insert(&mut self, key: K, value: V, bytes: usize) -> bool {
        if self.limit == 0 || bytes > self.budget {
            return false;
        }
        while self.bytes > self.budget - bytes || self.len >= self.limit {
            self.evict()
        }
        let s = Some(Slot {
            key,
            value,
            bytes,
            prev: None,
            next: None,
            key_next: None,
        });
        let i = if let Some(i) = self.free.pop() {
            self.slots[i] = s;
            i
        } else {
            let i = self.slots.len();
            self.slots.push(s);
            i
        };
        let old_tail = if let Some((_, last)) = self.keys.get_mut(&key) {
            let old = *last;
            *last = i;
            Some(old)
        } else {
            self.keys.insert(key, (i, i));
            None
        };
        if let Some(t) = old_tail {
            self.slot_mut(t).key_next = Some(i)
        }
        self.append(i);
        self.len += 1;
        self.bytes += bytes;
        true
    }
    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        let mut n = self.head;
        std::iter::from_fn(move || {
            let s = self.slot(n?);
            n = s.next;
            Some((&s.key, &s.value))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_content_core::ByteCache;

    fn random(state: &mut u64) -> u64 {
        *state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        *state >> 32
    }

    #[test]
    fn duplicate_entries_touch_and_evict_in_original_order() {
        let mut c = IndexedByteCache::new(9, 3);
        assert!(!c.insert(3, "oversize", 10));
        assert!(c.insert(1, "first", 3));
        assert!(c.insert(2, "second", 3));
        assert!(c.insert(1, "duplicate", 3));
        assert_eq!(c.get(1), Some(&"first"));
        assert_eq!(c.get(1), Some(&"duplicate"));
        assert_eq!(c.get(2), Some(&"second"));
        assert!(c.insert(3, "third", 3));
        assert_eq!(c.get(1), Some(&"duplicate"));
        assert_eq!(
            c.iter().map(|(&k, &v)| (k, v)).collect::<Vec<_>>(),
            [(2, "second"), (3, "third"), (1, "duplicate")]
        );
        assert_eq!(c.bytes, 9);
        assert_eq!(c.len, 3);
        assert!(c.slots.len() <= 3);
    }

    #[test]
    fn indexed_cache_matches_original_lru_under_mixed_operations() {
        let mut rng = 23;
        for (budget, limit) in [(0, 0), (0, 3), (10, 3), (170, 11), (4 * 1024 * 1024, 4096)] {
            let mut old = ByteCache::new(budget, limit);
            let mut new = IndexedByteCache::new(budget, limit);
            for i in 0usize..50_000 {
                let key = random(&mut rng) % if i.is_multiple_of(2) { 17 } else { 4224 };
                if random(&mut rng).is_multiple_of(3) {
                    let bytes = (random(&mut rng) % 350) as usize;
                    assert_eq!(old.insert((key, i), bytes), new.insert(key, i, bytes));
                } else {
                    let hit = old.iter().position(|(k, _)| *k == key);
                    assert_eq!(
                        hit.and_then(|j| old.touch(j)).map(|(_, v)| *v),
                        new.get(key).copied()
                    );
                }
                assert_eq!(old.len(), new.len);
                assert_eq!(old.bytes(), new.bytes);
                assert!(new.slots.len() <= limit);
                assert_eq!(new.slots.len(), new.len + new.free.len());
                if i.is_multiple_of(257) {
                    assert!(old.iter().copied().eq(new.iter().map(|(k, v)| (*k, *v))));
                    assert_eq!(
                        new.keys
                            .values()
                            .map(|(first, _)| {
                                let mut n = Some(*first);
                                let mut count = 0;
                                while let Some(i) = n {
                                    count += 1;
                                    n = new.slot(i).key_next;
                                    assert!(count <= new.len);
                                }
                                count
                            })
                            .sum::<usize>(),
                        new.len
                    );
                }
            }
        }
    }
}
