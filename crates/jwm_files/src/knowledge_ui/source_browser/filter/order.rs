//! A cancellable index sort. Sorting small runs and merging from the front
//! gives the GTK loop a yield point even during the final, largest merge.
use std::{cmp::Ordering, collections::VecDeque};

pub(super) const BLOCK: usize = 256;

#[derive(Default)]
pub(super) struct Sort {
    next: usize,
    runs: VecDeque<VecDeque<usize>>,
    merged: VecDeque<usize>,
}

impl Sort {
    /// Sort one block or emit at most one block of a merge. FIFO pairing
    /// keeps runs balanced, including when the final block is short.
    pub(super) fn advance(
        &mut self,
        len: usize,
        compare: impl Fn(usize, usize) -> Ordering,
    ) -> Option<Vec<usize>> {
        if self.next < len {
            let end = (self.next + BLOCK).min(len);
            let mut run: Vec<_> = (self.next..end).collect();
            run.sort_unstable_by(|&a, &b| compare(a, b));
            // Time-based orders often agree for long stretches. Preserve
            // those natural runs instead of repeatedly merging them.
            if let Some(previous) = self.runs.back_mut()
                && compare(*previous.back().unwrap(), run[0]).is_le()
            {
                previous.extend(run);
            } else {
                self.runs.push_back(run.into());
            }
            self.next = end;
            return None;
        }
        let [left, right, ..] = self.runs.make_contiguous() else {
            return Some(self.runs.pop_front().unwrap_or_default().into());
        };
        if self.merged.is_empty() {
            self.merged.reserve(left.len() + right.len());
        }
        for _ in 0..BLOCK {
            let take_left = match (left.front(), right.front()) {
                (Some(&a), Some(&b)) => compare(a, b).is_le(),
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => {
                    self.runs.pop_front();
                    self.runs.pop_front();
                    self.runs.push_back(std::mem::take(&mut self.merged));
                    break;
                }
            };
            self.merged.push_back(if take_left {
                left.pop_front().unwrap()
            } else {
                right.pop_front().unwrap()
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliced_permutations_equal_one_shot_sorts_for_partial_runs_and_equal_keys() {
        for len in [0, 1, 2, 127, 128, 129, 255, 256, 257, 10_003, 100_000] {
            let key = |i: usize| (i * 131 % 97, std::cmp::Reverse(i));
            let mut expected: Vec<_> = (0..len).collect();
            expected.sort_unstable_by_key(|&i| key(i));
            let mut sort = Sort::default();
            let mut steps = 0;
            let actual = loop {
                let before = sort.next;
                if let Some(rows) = sort.advance(len, |a, b| key(a).cmp(&key(b))) {
                    break rows;
                }
                assert!(sort.next - before <= BLOCK);
                steps += 1;
            };
            assert_eq!(actual, expected);
            assert!(steps >= len.div_ceil(BLOCK));
        }
    }
}
