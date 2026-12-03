//! Recent remote directory views, charged when the workspace hands them over.

use jwm_content_core::ByteCache;

const MAX_VIEWS: usize = 6;
const MAX_BYTES: usize = 24 * 1024 * 1024;

pub(super) struct ViewCache<K: Eq, V> {
    entries: ByteCache<(K, V)>,
}

impl<K: Eq, V> Default for ViewCache<K, V> {
    fn default() -> Self {
        Self {
            entries: ByteCache::new(MAX_BYTES, MAX_VIEWS),
        }
    }
}

impl<K: Eq, V> ViewCache<K, V> {
    pub(super) fn remember(&mut self, key: K, view: V, weight: usize) {
        self.forget(&key);
        self.entries.insert((key, view), weight);
    }

    pub(super) fn cached(&mut self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        let index = self
            .entries
            .iter()
            .position(|(candidate, _)| candidate == key)?;
        self.entries.touch(index).map(|(_, view)| view.clone())
    }

    pub(super) fn forget(&mut self, key: &K) {
        self.retain(|candidate| candidate != key);
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.entries.retain(|(key, _)| keep(key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn navigated_views_preserve_shared_snapshot_and_recent_entries() {
        let rows = Rc::new(vec!["row"]);
        let mut cache = ViewCache::default();
        cache.remember((1, "/old"), rows.clone(), 1);
        for location in ["/one", "/two", "/three", "/four", "/five"] {
            cache.remember((1, location), Rc::new(Vec::new()), 1);
        }
        let restored = cache.cached(&(1, "/old")).unwrap();
        assert!(Rc::ptr_eq(&rows, &restored));
        cache.remember((1, "/six"), Rc::new(Vec::new()), 1);

        assert_eq!(cache.entries.len(), 6);
        assert_eq!(cache.entries.bytes(), 6);
        assert!(cache.cached(&(1, "/old")).is_some());
        assert!(cache.cached(&(1, "/one")).is_none());
        assert!(cache.cached(&(1, "/six")).is_some());
    }

    #[test]
    fn weight_is_charged_once_and_released_on_replacement_and_eviction() {
        let mut cache = ViewCache::default();
        cache.remember("a", "first", MAX_BYTES / 2);
        cache.remember("b", "second", MAX_BYTES / 2);
        assert_eq!(cache.entries.bytes(), MAX_BYTES);
        assert_eq!(cache.cached(&"a"), Some("first"));
        cache.remember("c", "third", 1);
        assert_eq!(cache.entries.bytes(), MAX_BYTES / 2 + 1);
        assert_eq!(cache.cached(&"b"), None);
        assert_eq!(cache.cached(&"a"), Some("first"));

        cache.remember("a", "replacement", 10);
        assert_eq!(cache.entries.bytes(), 11);
        assert_eq!(cache.cached(&"a"), Some("replacement"));
        cache.remember("a", "oversized", usize::MAX);
        assert_eq!(cache.cached(&"a"), None);
        assert_eq!(cache.cached(&"c"), Some("third"));
        assert_eq!(cache.entries.bytes(), 1);
    }

    #[test]
    fn invalidation_removes_matching_keys_and_releases_their_weight() {
        let mut cache = ViewCache::default();
        cache.remember((1, "/shared"), "first tab", 3);
        cache.remember((2, "/shared"), "second tab", 5);
        cache.remember((2, "/other"), "unrelated", 8);
        cache.retain(|(_, location)| *location != "/shared");
        assert_eq!(cache.cached(&(1, "/shared")), None);
        assert_eq!(cache.cached(&(2, "/shared")), None);
        assert_eq!(cache.cached(&(2, "/other")), Some("unrelated"));
        assert_eq!(cache.entries.bytes(), 8);
        cache.forget(&(2, "/other"));
        assert_eq!(cache.entries.bytes(), 0);
    }
}
