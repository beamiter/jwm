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

