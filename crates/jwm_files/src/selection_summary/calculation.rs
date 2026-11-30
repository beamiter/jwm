use gtk4 as gtk;
use jwm_file_core::{FileEntry, FileKind};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Totals {
    pub(super) known_bytes: u128,
    pub(super) measured_files: u64,
    pub(super) unknown_files: u64,
}

pub(super) struct Calculation {
    target: gtk::Bitset,
    added: gtk::Bitset,
    removed: gtk::Bitset,
    totals: Totals,
    failed: bool,
}

impl Calculation {
    pub(super) fn new(target: gtk::Bitset, previous: Option<(&gtk::Bitset, Totals)>) -> Self {
        let target = target.copy();
        let added = target.copy();
        let (removed, totals) = match previous {
            Some((previous, totals)) => {
                added.subtract(previous);
                let removed = previous.copy();
                removed.subtract(&target);
                (removed, totals)
            }
            None => (gtk::Bitset::new_empty(), Totals::default()),
        };
        Self {
            target,
            added,
            removed,
            totals,
            failed: false,
        }
    }

    pub(super) fn target(&self) -> &gtk::Bitset {
        &self.target
    }

    pub(super) fn step(
        &mut self,
        entries: &[FileEntry],
        budget: usize,
    ) -> Result<Option<Totals>, ()> {
        if self.failed {
            return Err(());
        }
        // Even a zero-delta request must not accept an invalid target.
        if !self.target.is_empty() && self.target.maximum() as usize >= entries.len() {
            self.failed = true;
            return Err(());
        }
        for _ in 0..budget {
            let (positions, adding) = if !self.removed.is_empty() {
                (&self.removed, false)
            } else if !self.added.is_empty() {
                (&self.added, true)
            } else {
                break;
            };
            let position = positions.minimum();
            let result = entries.get(position as usize).ok_or(()).and_then(|entry| {
                if entry.kind != FileKind::Regular {
                    return Ok(());
                }
                match entry.bytes {
                    Some(bytes) => {
                        self.totals.known_bytes = if adding {
                            self.totals.known_bytes.checked_add(u128::from(bytes))
                        } else {
                            self.totals.known_bytes.checked_sub(u128::from(bytes))
                        }
                        .ok_or(())?;
                        self.totals.measured_files = if adding {
                            self.totals.measured_files.checked_add(1)
                        } else {
                            self.totals.measured_files.checked_sub(1)
                        }
                        .ok_or(())?;
                    }
                    None => {
                        self.totals.unknown_files = if adding {
                            self.totals.unknown_files.checked_add(1)
                        } else {
                            self.totals.unknown_files.checked_sub(1)
                        }
                        .ok_or(())?;
                    }
                }
                Ok(())
            });
            if result.is_err() {
                self.failed = true;
                return Err(());
            }
            positions.remove(position);
        }
        Ok((self.added.is_empty() && self.removed.is_empty()).then_some(self.totals))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::Location;

    fn entry(kind: FileKind, bytes: Option<u64>) -> FileEntry {
        FileEntry {
            name: "item".into(),
            location: Location::Local("/item".into()),
            kind,
            bytes,
            identity: None,
            modified: None,
        }
    }
    fn rows(values: &[u32]) -> gtk::Bitset {
        let rows = gtk::Bitset::new_empty();
        for value in values {
            rows.add(*value);
        }
        rows
    }

    #[test]
    #[ignore = "requires a private GTK display for selection bitsets"]
    fn native_delta_summary_is_exact_and_budgeted() {
        gtk::init().unwrap();
        mixed_sizes_are_exact_and_reversible_with_budgeted_deltas();
        large_superseding_request_uses_last_completed_baseline();
        invalid_rows_and_inconsistent_baseline_fail_closed();
    }

    fn mixed_sizes_are_exact_and_reversible_with_budgeted_deltas() {
        let entries = vec![
            entry(FileKind::Regular, Some(u64::MAX)),
            entry(FileKind::Regular, Some(u64::MAX)),
            entry(FileKind::Regular, None),
            entry(FileKind::Directory, Some(4096)),
            entry(FileKind::Symlink, Some(12)),
            entry(FileKind::Other, None),
        ];
        let target = rows(&[0, 1, 2, 3, 4, 5]);
        let mut calculation = Calculation::new(target.copy(), None);
        assert!(calculation.target().equals(&target));
        assert_eq!(calculation.step(&entries, 0), Ok(None));
        for _ in 0..5 {
            assert_eq!(calculation.step(&entries, 1), Ok(None));
        }
        let totals = calculation.step(&entries, 1).unwrap().unwrap();
        assert_eq!(
            totals,
            Totals {
                known_bytes: u128::from(u64::MAX) * 2,
                measured_files: 2,
                unknown_files: 1
            }
        );
        let mut reduced = Calculation::new(rows(&[1, 3]), Some((&target, totals)));
        assert_eq!(reduced.step(&entries, 3), Ok(None));
        assert_eq!(
            reduced.step(&entries, 1),
            Ok(Some(Totals {
                known_bytes: u128::from(u64::MAX),
                measured_files: 1,
                unknown_files: 0
            }))
        );
    }

    fn large_superseding_request_uses_last_completed_baseline() {
        let entries = vec![entry(FileKind::Regular, Some(3)); 10_000];
        let baseline = rows(&[0, 9999]);
        let totals = Totals {
            known_bytes: 6,
            measured_files: 2,
            unknown_files: 0,
        };
        let all = gtk::Bitset::new_range(0, entries.len() as u32);
        let mut abandoned = Calculation::new(all, Some((&baseline, totals)));
        assert_eq!(abandoned.step(&entries, 17), Ok(None));
        let mut latest = Calculation::new(rows(&[5000]), Some((&baseline, totals)));
        assert_eq!(latest.step(&entries, 2), Ok(None));
        assert_eq!(
            latest.step(&entries, 1),
            Ok(Some(Totals {
                known_bytes: 3,
                measured_files: 1,
                unknown_files: 0
            }))
        );
        let mut empty = Calculation::new(gtk::Bitset::new_empty(), None);
        assert_eq!(empty.step(&entries, 0), Ok(Some(Totals::default())));
    }

    fn invalid_rows_and_inconsistent_baseline_fail_closed() {
        let entries = vec![entry(FileKind::Regular, Some(4))];
        let mut invalid = Calculation::new(rows(&[1]), None);
        assert_eq!(invalid.step(&entries, 0), Err(()));
        assert_eq!(invalid.step(&entries, 1), Err(()));
        let mut underflow = Calculation::new(
            gtk::Bitset::new_empty(),
            Some((&rows(&[0]), Totals::default())),
        );
        assert_eq!(underflow.step(&entries, 1), Err(()));
    }
}
