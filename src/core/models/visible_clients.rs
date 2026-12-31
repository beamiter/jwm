//! A scrolling view usually contains only a few tiles. Keep membership on
//! the stack for small, bounded lists. Fall back to a hash set on large or
//! unbounded input so arbitrary strip sizes never require a quadratic scan.
use super::ClientKey;
use rustc_hash::FxHashSet;
use slotmap::Key;
use smallvec::SmallVec;

const INLINE: usize = 24;

pub(super) enum PendingClients {
    Inline(SmallVec<[ClientKey; INLINE]>),
    // These are local SlotMap keys. Window titles, classes and other
    // application-supplied values never enter this set.
    Many(FxHashSet<ClientKey>),
}

impl PendingClients {
    pub(super) fn new(keys: impl Iterator<Item = ClientKey>) -> Self {
        if keys.size_hint().1.is_some_and(|max| max <= INLINE) {
            let mut unique = SmallVec::new();
            let mut seen = 0_u64;
            for key in keys {
                // An unused bit rules out a duplicate. On collisions compare
                // the whole key, including its generation, as usual.
                let bit = 1_u64.wrapping_shl(key.data().as_ffi() as u32);
                if seen & bit == 0 || !unique.contains(&key) {
                    seen |= bit;
                    unique.push(key);
                }
            }
            Self::Inline(unique)
        } else {
            Self::Many(keys.collect())
        }
    }

    pub(super) fn contains(&self, key: &ClientKey) -> bool {
        match self {
            Self::Inline(keys) => keys.contains(key),
            Self::Many(keys) => keys.contains(key),
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Inline(keys) => keys.len(),
            Self::Many(keys) => keys.len(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // Only the caller's input determines order. We can freely compact
    // pending keys, including when the strip and the input order differ.
    pub(super) fn remove(&mut self, key: &ClientKey) -> bool {
        match self {
            Self::Inline(keys) => match keys.iter().position(|candidate| candidate == key) {
                Some(i) => {
                    keys.swap_remove(i);
                    true
                }
                None => false,
            },
            Self::Many(keys) => keys.remove(key),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slotmap::SlotMap;

    #[test]
    fn bit_collisions_and_reused_slots_only_consume_the_exact_generation() {
        let mut ids = SlotMap::<ClientKey, ()>::with_key();
        let slots: [_; 65] = std::array::from_fn(|_| ids.insert(()));
        let (first, distant) = (slots[0], slots[64]);
        ids.remove(first);
        let reused = ids.insert(());
        let keys = [first, distant, reused, distant, first];
        let mut inline = PendingClients::new(keys.into_iter());
        let mut iter = keys.into_iter();
        let mut many = PendingClients::new(std::iter::from_fn(|| iter.next()));
        assert!(matches!(inline, PendingClients::Inline(_)));
        assert!(matches!(many, PendingClients::Many(_)));
        for clients in [&mut inline, &mut many] {
            assert_eq!(clients.len(), 3);
            for key in [reused, distant, first] {
                assert!(clients.contains(&key));
                assert!(clients.remove(&key));
                assert!(!clients.remove(&key));
            }
            assert!(clients.is_empty());
        }
    }

    #[test]
    fn inline_and_indexed_sets_consume_the_same_keys_once() {
        let mut ids = SlotMap::<ClientKey, ()>::with_key();
        let keys: Vec<_> = (0..INLINE).map(|_| ids.insert(())).collect();
        let mut inline = PendingClients::new(keys.iter().copied());
        let mut many = PendingClients::new(keys.iter().copied().chain(keys.iter().copied()));
        assert!(matches!(inline, PendingClients::Inline(_)));
        assert!(matches!(many, PendingClients::Many(_)));
        for (remaining, key) in keys.iter().enumerate().rev() {
            assert!(inline.contains(key) && many.contains(key));
            assert!(inline.remove(key) && many.remove(key));
            assert!(!inline.remove(key) && !many.remove(key));
            assert_eq!(inline.len(), remaining);
            assert_eq!(many.len(), remaining);
        }
    }
}
