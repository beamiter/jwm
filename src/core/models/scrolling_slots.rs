//! Keep a temporarily hidden tile's place without exposing an empty column
//! to navigation, resizing, the overview or layout geometry.
use super::{ClientKey, ScrollingState};
use smallvec::SmallVec;

#[derive(Clone, Debug)]
pub(super) struct SuspendedColumn {
    // Logical coordinates include the hidden slots. The live vectors omit
    // them. Moving a tile must not carry its minimized neighbors with it.
    index: usize,
    width: f32,
    fully_hidden: bool,
    rows: SmallVec<[(usize, ClientKey); 2]>,
}

/// Merge sorted, distinct logical slots back into the compacted vector.
/// Move live values from the back so each one crosses all its gaps at once.
#[inline]
fn fill_slots<T: Default>(
    live: &mut Vec<T>,
    slots: impl ExactSizeIterator<Item = (usize, T)> + DoubleEndedIterator,
) {
    // Let Vec handle a few gaps or an entirely hidden strip.
    if slots.len() <= 4 || live.is_empty() {
        for (index, value) in slots {
            live.insert(index.min(live.len()), value);
        }
        return;
    }
    let mut end = live.len() + slots.len();
    live.resize_with(end, T::default);
    for (before, (index, value)) in slots.enumerate().rev() {
        // Clamp an imported strip's missing rows to its end. The live
        // values between this gap and the next shifted left by all
        // earlier gaps plus this one. Moving backwards avoids overwrites.
        let index = index.min(end - 1);
        debug_assert!(index >= before);
        for dst in (index + 1..end).rev() {
            live.swap(dst, dst - before - 1);
        }
        live[index] = value;
        end = index;
    }
}

impl ScrollingState {
    // The records are sorted. Each absent column before our destination
    // shifts that destination by one, including consecutive gaps.
    fn logical_column(&self, mut index: usize) -> usize {
        for saved in &self.suspended {
            if saved.index > index {
                break;
            }
            index += usize::from(saved.fully_hidden);
        }
        index
    }

    pub(crate) fn swap_columns(&mut self, from: usize, to: usize) {
        self.ensure_column_metadata();
        self.columns.swap(from, to);
        self.column_width_factors.swap(from, to);
        self.focused_clients.swap(from, to);
        self.set_focused_column(to);

        let (a, b) = (self.logical_column(from), self.logical_column(to));
        for column in &mut self.suspended {
            if column.index == a {
                column.index = b;
            } else if column.index == b {
                column.index = a;
            }
        }
        self.suspended.sort_unstable_by_key(|column| column.index);
    }

    /// Remove one visible row for a move. The caller can still address
    /// the destination by its old index until it compacts empty columns.
    pub(crate) fn take_tile(&mut self, column: usize, row: usize) -> ClientKey {
        let key = self.columns[column].remove(row);
        if self.suspended.is_empty() {
            return key;
        }
        let index = self.logical_column(column);
        let empty = self.columns[column].is_empty();
        if let Some(saved) = self.suspended.iter_mut().find(|saved| saved.index == index) {
            for (hidden_before, (position, _)) in saved.rows.iter_mut().enumerate() {
                // Only the visible rows before a gap can shift it.
                if *position > row + hidden_before {
                    *position -= 1;
                }
            }
            if empty {
                saved.fully_hidden = true;
                saved.width = self
                    .column_width_factors
                    .get(column)
                    .copied()
                    .unwrap_or(saved.width);
            }
        } else if empty {
            // There is no saved row to keep this column alive.
            for saved in &mut self.suspended {
                if saved.index > index {
                    saved.index -= 1;
                }
            }
        }
        key
    }

    pub(crate) fn insert_column(&mut self, index: usize, key: ClientKey, width: f32) {
        self.ensure_column_metadata();
        let logical = self.logical_column(index);
        for saved in &mut self.suspended {
            if saved.index >= logical {
                saved.index += 1;
            }
        }
        self.columns.insert(index, vec![key]);
        self.column_width_factors.insert(index, width);
        self.focused_clients.insert(index, Some(key));
        self.set_focused_column(index);
    }

    /// Materialize the saved rows only when membership changes. Reinserting
    /// *all* of them before the next projection preserves logical indices
    /// even if adjacent minimized columns return in reverse order.
    pub(super) fn restore_suspended_if_changed(
        &mut self,
        visible: impl Fn(ClientKey) -> bool,
        suspended: impl Fn(ClientKey) -> bool,
    ) {
        if self.suspended.is_empty() {
            return;
        }
        // A departing visible neighbor can also shift the recorded slots.
        let changed = self
            .suspended
            .iter()
            .any(|column| column.rows.iter().any(|&(_, key)| !suspended(key)))
            || self.columns.iter().flatten().any(|&key| !visible(key));
        if !changed {
            return;
        }

        self.ensure_column_metadata();
        // Restore rows into their live columns before moving any columns.
        let mut missing = 0;
        self.suspended.retain(|saved| {
            // Only the entirely missing columns shift a live index.
            debug_assert!(saved.index >= missing);
            if !saved.fully_hidden
                && let Some(column) = self.columns.get_mut(saved.index - missing)
            {
                fill_slots(column, saved.rows.iter().copied());
                return false;
            }
            let index = saved.index.min(self.columns.len() + missing);
            missing += 1;
            if let Some(focused) = &mut self.focused_column
                && *focused >= index
            {
                *focused += 1;
            }
            true
        });
        if missing == 0 {
            return;
        }
        fill_slots(
            &mut self.column_width_factors,
            self.suspended.iter().map(|s| (s.index, s.width)),
        );
        fill_slots(
            &mut self.focused_clients,
            self.suspended.iter().map(|s| (s.index, None)),
        );
        fill_slots(
            &mut self.columns,
            self.suspended.iter().map(|s| {
                let column = s.rows.iter().map(|&(_, key)| key).collect();
                (s.index, column)
            }),
        );
        self.suspended.clear();
    }

    /// Called only when a newly suspended row survived membership cleanup.
    /// The normal focus-only arrange does not allocate a second strip.
    pub(super) fn suspend_rows(&mut self, suspended: impl Fn(ClientKey) -> bool) {
        debug_assert!(self.suspended.is_empty());
        for (index, column) in self.columns.iter_mut().enumerate() {
            let mut rows = SmallVec::new();
            let mut row = 0;
            column.retain(|&key| {
                let hidden = suspended(key);
                if hidden {
                    rows.push((row, key));
                }
                row += 1;
                !hidden
            });
            if !rows.is_empty() {
                self.suspended.push(SuspendedColumn {
                    index,
                    width: self.column_width_factors[index],
                    fully_hidden: column.is_empty(),
                    rows,
                });
            }
        }
        self.retain_non_empty_columns();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slotmap::SlotMap;

    #[test]
    fn batch_restore_matches_individual_inserts_even_after_a_strip_shrinks() {
        for mask in 0_u16..1 << 10 {
            let (mut slots, mut live) = (Vec::new(), Vec::new());
            for index in 0..10 {
                if mask & (1 << index) == 0 {
                    live.push(index + 1);
                } else {
                    slots.push((index, index + 1));
                }
            }
            for len in 0..=live.len() {
                let mut actual = live[..len].to_vec();
                let mut expected = actual.clone();
                for &(index, value) in &slots {
                    expected.insert(index.min(expected.len()), value);
                }
                fill_slots(&mut actual, slots.iter().copied());
                assert_eq!(actual, expected, "mask={mask:b} len={len}");
            }
        }
    }

    #[test]
    fn batch_restore_keeps_widths_and_focus_across_partial_and_whole_columns() {
        let mut ids = SlotMap::<ClientKey, ()>::with_key();
        let keys: Vec<_> = (0..120).map(|_| ids.insert(())).collect();
        let columns: Vec<_> = keys.chunks(10).map(<[_]>::to_vec).collect();
        let mut state = ScrollingState::new();
        state.columns = columns.clone();
        state.column_width_factors = (0..12).map(|i| 0.5 + i as f32 / 16.0).collect();
        let mut widths = state.column_width_factors.clone();
        state.remember_focus(keys[119]);
        let visible: Vec<_> = columns
            .iter()
            .skip(1)
            .step_by(2)
            .flat_map(|col| col.iter().skip(1).step_by(2).copied())
            .collect();
        state.sync_layout_clients(
            visible.iter().copied(),
            |_| unreachable!(),
            |k| !visible.contains(&k),
        );
        assert_eq!(state.focused_column, Some(5));
        state.column_width_factors[2] = 1.75;
        widths[5] = 1.75;
        state.sync_layout_clients(keys.iter().copied(), |_| unreachable!(), |_| false);
        assert_eq!(state.columns, columns);
        assert_eq!(state.column_width_factors, widths);
        assert_eq!(state.focused_column, Some(11));
        assert_eq!(state.target_for_column(11), Some(keys[119]));
        assert!(state.suspended.is_empty());
    }

    #[test]
    fn staggered_minimizes_survive_reverse_restore_and_a_departing_neighbor() {
        let mut keys = SlotMap::<ClientKey, ()>::with_key();
        let [a, b, c, d, e] = std::array::from_fn(|_| keys.insert(()));
        let mut state = ScrollingState::new();
        state.columns = vec![vec![a], vec![b, c], vec![d], vec![e]];
        state.column_width_factors = vec![0.75, 1.25, 1.5, 1.0];
        state.remember_focus(e);
        state.attach_new_windows_to_focused_column = true;
        let mut check =
            |visible: &[ClientKey], hidden: &[ClientKey], columns: &[Vec<ClientKey>]| {
                state.sync_layout_clients(
                    visible.iter().copied(),
                    |_| unreachable!("return is not admission"),
                    |k| hidden.contains(&k),
                );
                assert_eq!(state.columns, columns);
                assert_eq!(state.focused_column, Some(columns.len() - 1));
                assert_eq!(state.focused_clients.last(), Some(&Some(e)));
            };
        check(&[a, c, d, e], &[b], &[vec![a], vec![c], vec![d], vec![e]]);
        check(&[a, e], &[b, c, d], &[vec![a], vec![e]]);
        check(&[e], &[b, c, d], &[vec![e]]);
        check(&[e, d], &[b, c], &[vec![d], vec![e]]);
        check(&[e, d, c], &[b], &[vec![c], vec![d], vec![e]]);
        check(&[e, d, c, b], &[], &[vec![b, c], vec![d], vec![e]]);
        assert_eq!(state.column_width_factors, [1.25, 1.5, 1.0]);
        assert!(state.suspended.is_empty());
    }

    #[test]
    fn dragging_a_visible_row_preserves_gaps_and_the_order_of_its_neighbors() {
        let mut keys = SlotMap::<ClientKey, ()>::with_key();
        let [a, b, c, d, e, f] = std::array::from_fn(|_| keys.insert(()));
        let mut state = ScrollingState::new();
        state.columns = vec![vec![a], vec![b, c, d, e], vec![f]];
        state.column_width_factors = vec![0.75, 1.25, 1.5];
        state.remember_focus(b);
        state.sync_layout_clients(
            [b, e, f].into_iter(),
            |_| unreachable!(),
            |k| [a, c, d].contains(&k),
        );
        assert_eq!(state.take_tile(0, 0), b);
        state.retain_non_empty_columns();
        state.insert_column(1, b, 0.5);
        state.swap_columns(0, 2);
        state.sync_layout_clients(
            [a, b, c, d, e, f].into_iter(),
            |_| unreachable!(),
            |_| false,
        );
        assert_eq!(state.columns, [vec![a], vec![f], vec![b], vec![c, d, e]]);
        assert_eq!(state.column_width_factors, [0.75, 1.5, 0.5, 1.25]);
        assert_eq!(state.focused_column, Some(3));
        assert_eq!(state.target_for_column(3), Some(e));
    }

    #[test]
    fn suspended_rows_follow_a_moved_peer_but_do_not_transfer_to_a_reused_slot() {
        let mut keys = SlotMap::<ClientKey, ()>::with_key();
        let [a, b, c] = std::array::from_fn(|_| keys.insert(()));
        let mut state = ScrollingState::new();
        state.columns = vec![vec![a, b], vec![c]];
        state.column_width_factors = vec![0.75, 1.25];
        state.remember_focus(c);
        state.sync_layout_clients([b, c].into_iter(), |_| unreachable!(), |k| k == a);
        state.swap_columns(0, 1);
        state.remember_focus(c);
        state.sync_layout_clients([a, b, c].into_iter(), |_| unreachable!(), |_| false);
        assert_eq!(state.columns, [vec![c], vec![a, b]]);
        assert_eq!(state.column_width_factors, [1.25, 0.75]);
        state.sync_layout_clients([a, b].into_iter(), |_| unreachable!(), |k| k == c);
        keys.remove(c);
        let replacement = keys.insert(());
        state.sync_layout_clients(
            [a, b, replacement].into_iter(),
            |key| {
                assert_eq!(key, replacement);
                Some(0.5)
            },
            |_| false,
        );
        assert_eq!(state.columns, [vec![a, b], vec![replacement]]);
        assert_eq!(state.column_width_factors, [0.75, 0.5]);
        assert!(state.suspended.is_empty());
    }
}
