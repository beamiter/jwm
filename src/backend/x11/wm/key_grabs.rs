//! Replace passive X11 key grabs without releasing unchanged shortcuts.
//!
//! MappingNotify can arrive during a chord. Keep old grabs through keymap
//! queries, install additions first, then remove only obsolete native tuples.
//! Both transports use this coordinator and acknowledge each state change.

use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct NativeGrab {
    pub root: u32,
    pub keycode: u8,
    pub modifiers: u16,
}

#[derive(Clone, Copy)]
pub(crate) struct GrabBinding {
    pub keysym: u32,
    pub critical: bool,
}

pub(crate) struct ResolvedGrabs {
    root: u32,
    entries: BTreeMap<NativeGrab, GrabBinding>,
}

impl ResolvedGrabs {
    pub(crate) fn new(root: u32) -> Self {
        Self {
            root,
            entries: BTreeMap::new(),
        }
    }

    pub(crate) fn add(&mut self, keycode: u8, modifiers: u16, keysym: u32, critical: bool) {
        let key = NativeGrab {
            root: self.root,
            keycode,
            modifiers,
        };
        self.entries
            .entry(key)
            .and_modify(|binding| binding.critical |= critical)
            .or_insert(GrabBinding { keysym, critical });
    }
}

pub(crate) trait GrabRequests {
    type Error;
    /// True means acknowledged success. False is a warning-only rejection,
    /// which must remain eligible for another attempt on the next refresh.
    fn grab(&mut self, key: NativeGrab, binding: GrabBinding) -> Result<bool, Self::Error>;
    fn ungrab(&mut self, key: NativeGrab) -> Result<(), Self::Error>;
    fn clear_root(&mut self, root: u32) -> Result<(), Self::Error>;
}

#[derive(Default)]
pub(crate) struct InstalledGrabs {
    installed: BTreeSet<NativeGrab>,
}

impl InstalledGrabs {
    pub(crate) fn add<T: GrabRequests>(
        &mut self,
        requests: &mut T,
        prepare: impl FnOnce(&mut T) -> Result<ResolvedGrabs, T::Error>,
    ) -> Result<(), T::Error> {
        self.update(requests, prepare, false)
    }

    pub(crate) fn replace<T: GrabRequests>(
        &mut self,
        requests: &mut T,
        prepare: impl FnOnce(&mut T) -> Result<ResolvedGrabs, T::Error>,
    ) -> Result<(), T::Error> {
        self.update(requests, prepare, true)
    }

    fn update<T: GrabRequests>(
        &mut self,
        requests: &mut T,
        prepare: impl FnOnce(&mut T) -> Result<ResolvedGrabs, T::Error>,
        remove_obsolete: bool,
    ) -> Result<(), T::Error> {
        let desired = prepare(requests)?;
        for (&key, &binding) in &desired.entries {
            if !self.installed.contains(&key) && requests.grab(key, binding)? {
                self.installed.insert(key);
            }
        }
        if remove_obsolete {
            let obsolete: Vec<_> = self
                .installed
                .iter()
                .copied()
                .filter(|key| key.root == desired.root && !desired.entries.contains_key(key))
                .collect();
            for key in obsolete {
                requests.ungrab(key)?;
                self.installed.remove(&key);
            }
        }
        Ok(())
    }

    pub(crate) fn clear_root<T: GrabRequests>(
        &mut self,
        requests: &mut T,
        root: u32,
    ) -> Result<(), T::Error> {
        requests.clear_root(root)?;
        self.installed.retain(|key| key.root != root);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: u32 = 100;
    const TERM: NativeGrab = NativeGrab {
        root: ROOT,
        keycode: 57,
        modifiers: 9,
    };

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Operation {
        Prepare,
        Grab(NativeGrab),
        Ungrab(NativeGrab),
        Clear(u32),
    }

    #[derive(Debug)]
    struct Boundary {
        operation: Operation,
        after: bool,
        // A synthetic chord is routed by this ownership snapshot at every
        // boundary, including query boundaries and rejected requests.
        owned: BTreeSet<NativeGrab>,
    }

    #[derive(Default)]
    struct Server {
        owned: BTreeSet<NativeGrab>,
        boundaries: Vec<Boundary>,
        denied_grabs: BTreeSet<NativeGrab>,
        denied_ungrabs: BTreeSet<NativeGrab>,
        warnings: Vec<NativeGrab>,
    }

    impl Server {
        fn boundary(&mut self, operation: Operation, after: bool) {
            self.boundaries.push(Boundary {
                operation,
                after,
                owned: self.owned.clone(),
            });
        }

        fn prepare(
            &mut self,
            desired: ResolvedGrabs,
            fail: bool,
        ) -> Result<ResolvedGrabs, &'static str> {
            self.boundary(Operation::Prepare, false);
            self.boundary(Operation::Prepare, true);
            if fail {
                Err("mapping query failed")
            } else {
                Ok(desired)
            }
        }

        fn routed_to_wm_at_every_boundary(&self, chord: NativeGrab) -> bool {
            !self.boundaries.is_empty() && self.boundaries.iter().all(|b| b.owned.contains(&chord))
        }
    }

    impl GrabRequests for Server {
        type Error = &'static str;

        fn grab(&mut self, key: NativeGrab, binding: GrabBinding) -> Result<bool, Self::Error> {
            self.boundary(Operation::Grab(key), false);
            let result = if self.denied_grabs.contains(&key) {
                if binding.critical {
                    Err("critical grab rejected")
                } else {
                    self.warnings.push(key);
                    Ok(false)
                }
            } else {
                self.owned.insert(key);
                Ok(true)
            };
            self.boundary(Operation::Grab(key), true);
            result
        }

        fn ungrab(&mut self, key: NativeGrab) -> Result<(), Self::Error> {
            self.boundary(Operation::Ungrab(key), false);
            let result = if self.denied_ungrabs.contains(&key) {
                Err("ungrab rejected")
            } else {
                self.owned.remove(&key);
                Ok(())
            };
            self.boundary(Operation::Ungrab(key), true);
            result
        }

        fn clear_root(&mut self, root: u32) -> Result<(), Self::Error> {
            self.boundary(Operation::Clear(root), false);
            self.owned.retain(|key| key.root != root);
            self.boundary(Operation::Clear(root), true);
            Ok(())
        }
    }

    fn fixture(keys: &[NativeGrab]) -> (InstalledGrabs, Server) {
        let owned: BTreeSet<_> = keys.iter().copied().collect();
        (
            InstalledGrabs {
                installed: owned.clone(),
            },
            Server {
                owned,
                ..Server::default()
            },
        )
    }

    fn plan(keys: &[NativeGrab]) -> ResolvedGrabs {
        let mut result = ResolvedGrabs::new(ROOT);
        for key in keys {
            result.add(key.keycode, key.modifiers, 0, false);
        }
        result
    }

    fn key(keycode: u8) -> NativeGrab {
        NativeGrab { keycode, ..TERM }
    }

    fn checked_replace(state: &mut InstalledGrabs, server: &mut Server, desired: ResolvedGrabs) {
        state
            .replace(server, |server| server.prepare(desired, false))
            .unwrap();
        assert_eq!(
            state.installed, server.owned,
            "bookkeeping must match acknowledged server state"
        );
    }

    #[test]
    fn unchanged_terminal_chord_survives_every_replacement_boundary() {
        // Test both redundant MappingNotify and unrelated binding changes.
        for desired in [plan(&[TERM, key(60)]), plan(&[TERM, key(61)])] {
            let (mut state, mut server) = fixture(&[TERM, key(60)]);
            checked_replace(&mut state, &mut server, desired);
            assert!(
                server.routed_to_wm_at_every_boundary(TERM),
                "terminal chord leaked to client: {:?}",
                server.boundaries
            );
        }
    }

    #[test]
    fn keycode_move_installs_destination_before_releasing_source() {
        let moved = key(58);
        let (mut state, mut server) = fixture(&[TERM]);
        checked_replace(&mut state, &mut server, plan(&[moved]));
        assert!(
            server
                .boundaries
                .iter()
                .all(|b| b.owned.contains(&TERM) || b.owned.contains(&moved))
        );
        assert_eq!(server.owned, BTreeSet::from([moved]));
    }

    #[test]
    fn numlock_move_preserves_unlocked_and_caps_while_replacing_lock_variants() {
        let old: Vec<_> = [9, 11, 25, 27]
            .into_iter()
            .map(|modifiers| NativeGrab { modifiers, ..TERM })
            .collect();
        let new: Vec<_> = [9, 11, 137, 139]
            .into_iter()
            .map(|modifiers| NativeGrab { modifiers, ..TERM })
            .collect();
        let (mut state, mut server) = fixture(&old);
        checked_replace(&mut state, &mut server, plan(&new));
        for chord in [
            TERM,
            NativeGrab {
                modifiers: 11,
                ..TERM
            },
        ] {
            assert!(server.routed_to_wm_at_every_boundary(chord));
        }
        assert_eq!(server.owned, new.into_iter().collect());
    }

    #[test]
    fn query_failure_preserves_previous_grabs() {
        let (mut state, mut server) = fixture(&[TERM, key(60)]);
        let before = state.installed.clone();
        assert!(matches!(
            state.replace(&mut server, |s| s.prepare(plan(&[]), true)),
            Err("mapping query failed")
        ));
        assert_eq!(state.installed, before);
        assert_eq!(server.owned, before);
        assert!(server.routed_to_wm_at_every_boundary(TERM));
    }

    #[test]
    fn warning_only_rejection_is_not_cached_and_can_be_retried() {
        let added = key(40);
        let (mut state, mut server) = fixture(&[TERM]);
        server.denied_grabs.insert(added);
        checked_replace(&mut state, &mut server, plan(&[TERM, added]));
        assert!(!state.installed.contains(&added));
        assert_eq!(server.warnings, [added]);
        server.denied_grabs.clear();
        checked_replace(&mut state, &mut server, plan(&[TERM, added]));
        assert!(state.installed.contains(&added));
        assert!(server.routed_to_wm_at_every_boundary(TERM));
    }

    #[test]
    fn fatal_addition_retains_old_and_successful_partial_additions_for_retry() {
        let added = key(40);
        let critical = key(41);
        let obsolete = key(60);
        let (mut state, mut server) = fixture(&[TERM, obsolete]);
        server.denied_grabs.insert(critical);
        let desired = || {
            let mut result = plan(&[TERM, added, critical]);
            // Deduplication must preserve criticality regardless of order.
            result.add(critical.keycode, critical.modifiers, 0, true);
            result
        };
        assert!(matches!(
            state.replace(&mut server, |s| s.prepare(desired(), false)),
            Err("critical grab rejected")
        ));
        assert_eq!(state.installed, BTreeSet::from([TERM, obsolete, added]));
        assert_eq!(state.installed, server.owned);
        server.denied_grabs.clear();
        checked_replace(&mut state, &mut server, desired());
        assert_eq!(state.installed, BTreeSet::from([TERM, added, critical]));
        assert!(server.routed_to_wm_at_every_boundary(TERM));
    }

    #[test]
    fn rejected_removal_stays_tracked_until_a_successful_retry() {
        let removed_first = key(40);
        let rejected = key(41);
        let (mut state, mut server) = fixture(&[TERM, removed_first, rejected]);
        server.denied_ungrabs.insert(rejected);
        assert!(matches!(
            state.replace(&mut server, |s| s.prepare(plan(&[TERM]), false)),
            Err("ungrab rejected")
        ));
        assert_eq!(state.installed, BTreeSet::from([TERM, rejected]));
        assert_eq!(state.installed, server.owned);
        server.denied_ungrabs.clear();
        checked_replace(&mut state, &mut server, plan(&[TERM]));
        assert!(server.routed_to_wm_at_every_boundary(TERM));
    }

    #[test]
    fn empty_set_and_explicit_cleanup_release_bindings_without_touching_other_roots() {
        let foreign = NativeGrab {
            root: ROOT + 1,
            ..TERM
        };
        let (mut state, mut server) = fixture(&[TERM, foreign]);
        checked_replace(&mut state, &mut server, plan(&[]));
        assert_eq!(server.owned, BTreeSet::from([foreign]));
        checked_replace(&mut state, &mut server, plan(&[TERM]));
        state.clear_root(&mut server, ROOT).unwrap();
        assert_eq!(state.installed, server.owned);
        checked_replace(&mut state, &mut server, plan(&[TERM]));
        assert_eq!(server.owned, BTreeSet::from([TERM, foreign]));
        assert!(
            server
                .boundaries
                .iter()
                .any(|b| b.operation == Operation::Clear(ROOT) && b.after)
        );
    }

    #[test]
    fn legacy_wildcard_clear_deterministically_leaks_terminal_chord() {
        let (mut state, mut server) = fixture(&[TERM, key(60)]);
        // Negative control: the historical policy cleared all grabs before
        // the mapping query. The same routing oracle detects that interval.
        state.clear_root(&mut server, ROOT).unwrap();
        checked_replace(&mut state, &mut server, plan(&[TERM, key(60)]));
        assert!(!server.routed_to_wm_at_every_boundary(TERM));
        assert!(
            server
                .boundaries
                .iter()
                .any(|boundary| boundary.operation == Operation::Prepare
                    && !boundary.owned.contains(&TERM))
        );
        assert!(
            server.owned.contains(&TERM),
            "eventual reinstallation cannot recover a lost press"
        );
    }

    #[test]
    fn additive_installations_are_tracked_for_later_replacement() {
        let (mut state, mut server) = fixture(&[TERM]);
        state
            .add(&mut server, |s| s.prepare(plan(&[key(60)]), false))
            .unwrap();
        assert_eq!(server.owned, BTreeSet::from([TERM, key(60)]));
        checked_replace(&mut state, &mut server, plan(&[TERM]));
        assert_eq!(server.owned, BTreeSet::from([TERM]));
        assert!(server.routed_to_wm_at_every_boundary(TERM));
    }
}
