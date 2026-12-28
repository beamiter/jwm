//! Collapse the adjacent StructureNotify/SubstructureNotify deliveries of one
//! native map. Keep every other event and every subsequent mapping lifetime.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MapNotification {
    pub window: u32,
    pub delivery: u32,
    pub sequence: u16,
    pub override_redirect: bool,
    pub synthetic: bool,
}

pub(crate) struct MapNotifications {
    root: u32,
    previous: Option<MapNotification>,
}

impl MapNotifications {
    pub(crate) fn new(root: u32) -> Self {
        Self {
            root,
            previous: None,
        }
    }

    /// Observe every raw event, including ignored events and protocol errors.
    /// Empty polls and fairness boundaries preserve an unfinished delivery pair.
    pub(crate) fn duplicate(&mut self, event: Option<MapNotification>) -> bool {
        let previous = self.previous.take();
        let Some(event) = event.filter(|event| {
            !event.synthetic
                && event.window != self.root
                && (event.delivery == self.root || event.delivery == event.window)
        }) else {
            return false;
        };
        if previous.is_some_and(|previous| {
            previous.window == event.window
                && previous.sequence == event.sequence
                && previous.override_redirect == event.override_redirect
                && previous.delivery != event.delivery
        }) {
            return true;
        }
        self.previous = Some(event);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: u32 = 1;
    fn own() -> MapNotification {
        MapNotification {
            window: 7,
            delivery: 7,
            sequence: 42,
            override_redirect: false,
            synthetic: false,
        }
    }
    fn parent() -> MapNotification {
        MapNotification {
            delivery: ROOT,
            ..own()
        }
    }

    #[test]
    fn adjacent_native_pairs_collapse_in_both_orders_without_reusing_a_pair() {
        for pair in [[own(), parent()], [parent(), own()]] {
            let mut maps = MapNotifications::new(ROOT);
            assert!(!maps.duplicate(Some(pair[0])));
            assert!(maps.duplicate(Some(pair[1])));
            assert!(!maps.duplicate(Some(pair[0])));
            assert!(maps.duplicate(Some(pair[1])));
        }
    }

    #[test]
    fn unrelated_events_and_unmaps_preserve_same_sequence_remaps() {
        let mut maps = MapNotifications::new(ROOT);
        assert!(!maps.duplicate(Some(own())));
        assert!(!maps.duplicate(None)); // Any intervening event, including UnmapNotify.
        assert!(!maps.duplicate(Some(parent())));
        assert!(!maps.duplicate(None));
        assert!(!maps.duplicate(Some(own())));
        assert!(maps.duplicate(Some(parent())));
        assert!(!maps.duplicate(None));
        assert!(!maps.duplicate(Some(own())));
        assert!(maps.duplicate(Some(parent())));
    }

    #[test]
    fn only_identical_native_maps_with_distinct_root_and_self_delivery_collapse() {
        for changed in [
            own(), // Same delivery is not the second half of a pair.
            MapNotification {
                window: 8,
                delivery: ROOT,
                ..own()
            },
            MapNotification {
                sequence: 43,
                ..parent()
            },
            MapNotification {
                override_redirect: true,
                ..parent()
            },
            MapNotification {
                delivery: 99,
                ..parent()
            },
            MapNotification {
                synthetic: true,
                ..parent()
            },
        ] {
            let mut maps = MapNotifications::new(ROOT);
            assert!(!maps.duplicate(Some(own())));
            assert!(!maps.duplicate(Some(changed)), "{changed:?}");
        }
        let mut maps = MapNotifications::new(ROOT);
        assert!(!maps.duplicate(Some(MapNotification {
            synthetic: true,
            ..own()
        })));
        assert!(!maps.duplicate(Some(parent())));
    }
}
