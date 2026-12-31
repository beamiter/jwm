//! Identity matching for session placement and monitor order. Class and
//! instance are opaque strings except for ASCII case, even under a locale
//! with different Unicode case rules.

use super::{ClientKey, SessionEntry, SessionWindowIdentity};
use smallvec::SmallVec;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

#[derive(Clone, Copy, Eq)]
struct Field<'a>(&'a str);

impl PartialEq for Field<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(other.0)
    }
}

impl Hash for Field<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Write folded bytes a word at a time without allocating strings.
        // The length distinguishes a partial last word from embedded NULs,
        // and preserves the boundary between class and instance.
        self.0.len().hash(state);
        for chunk in self.0.as_bytes().chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            word.make_ascii_lowercase();
            state.write(&word);
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub(super) struct Identity<'a> {
    class: Field<'a>,
    instance: Field<'a>,
}

impl<'a> Identity<'a> {
    pub(super) fn new(class: &'a str, instance: &'a str) -> Self {
        Self {
            class: Field(class),
            instance: Field(instance),
        }
    }

    fn blank(self) -> Self {
        Self {
            instance: Field(""),
            ..self
        }
    }
}

impl<'a> From<&'a SessionWindowIdentity> for Identity<'a> {
    fn from(saved: &'a SessionWindowIdentity) -> Self {
        Self::new(&saved.class, &saved.instance)
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    #[default]
    Missing,
    Unique(usize),
    Ambiguous,
}

impl Choice {
    fn add(&mut self, index: usize) {
        *self = match *self {
            Self::Missing => Self::Unique(index),
            _ => Self::Ambiguous,
        };
    }
}

// An empty instance accepts *every* entry of its class, including other
// empty instances. A named instance considers blanks only on an exact miss.
// Keep a tied best rank as Ambiguous, never falling back to the weaker rank.
fn best<'a>(
    candidates: impl Iterator<Item = (usize, Identity<'a>)>,
    queries: impl Iterator<Item = Identity<'a>> + Clone,
) -> Vec<Choice> {
    let need_classes = queries.clone().any(|id| id.instance.0.is_empty());
    let mut classes = HashMap::<Field, Choice>::new();
    let mut instances =
        HashMap::<Identity, Choice>::with_capacity(candidates.size_hint().1.unwrap_or_default());
    for (index, id) in candidates {
        if id.class.0.is_empty() {
            continue;
        }
        if need_classes {
            classes.entry(id.class).or_default().add(index);
        }
        instances.entry(id).or_default().add(index);
    }
    queries
        .map(|id| {
            let choice = if id.instance.0.is_empty() {
                classes.get(&id.class)
            } else {
                instances.get(&id).or_else(|| instances.get(&id.blank()))
            };
            choice.copied().unwrap_or_default()
        })
        .collect()
}

// For desktop-sized inputs a bounded pass over pairs avoids creating two
// hash tables. If either side is small the work is still linear in the other.
const DIRECT_LIMIT: usize = 16;

#[derive(Clone, Copy, Default)]
struct Ranked {
    choice: Choice,
    exact: bool,
}

impl Ranked {
    fn add(&mut self, index: usize, exact: bool) {
        if exact && !self.exact {
            self.choice = Choice::Unique(index);
            self.exact = true;
        } else if exact == self.exact {
            self.choice.add(index);
        }
    }
}

fn settle(mut matches: Vec<Choice>, owner: impl Fn(usize) -> Choice) -> Vec<Choice> {
    for (j, choice) in matches.iter_mut().enumerate() {
        if let Choice::Unique(i) = *choice
            && owner(i) != Choice::Unique(j)
        {
            *choice = Choice::Ambiguous;
        }
    }
    matches
}

pub(super) fn placements(saved: &[SessionEntry], live: &[(ClientKey, &str, &str)]) -> Vec<Choice> {
    if live.is_empty() || saved.is_empty() {
        return vec![Choice::Missing; live.len()];
    }
    if live.len().min(saved.len()) > DIRECT_LIMIT {
        return indexed_placements(saved, live);
    }
    let mut owners: SmallVec<[Ranked; DIRECT_LIMIT]> =
        smallvec::smallvec![Ranked::default(); saved.len()];
    let owners = owners.as_mut_slice();
    let mut matches = Vec::with_capacity(live.len());
    for (j, &(_, class, instance)) in live.iter().enumerate() {
        let mut best = Ranked::default();
        if !class.is_empty() {
            for (i, entry) in saved.iter().enumerate() {
                if entry.tags == 0 || !entry.class.eq_ignore_ascii_case(class) {
                    continue;
                }
                let exact = !instance.is_empty() && !entry.instance.is_empty();
                if exact && !entry.instance.eq_ignore_ascii_case(instance) {
                    continue;
                }
                best.add(i, exact);
                owners[i].add(j, exact);
            }
        }
        matches.push(best.choice);
    }
    settle(matches, |i| owners[i].choice)
}

pub(super) fn indexed_placements(
    saved: &[SessionEntry],
    live: &[(ClientKey, &str, &str)],
) -> Vec<Choice> {
    let saved_ids = saved.iter().map(|e| Identity::new(&e.class, &e.instance));
    let live_ids = live
        .iter()
        .map(|&(_, class, instance)| Identity::new(class, instance));
    let matches = best(
        saved_ids
            .clone()
            .enumerate()
            .filter(|(i, _)| saved[*i].tags != 0),
        live_ids.clone(),
    );
    // A missing or tied candidate cannot become unique in the reverse
    // direction. Duplicate application groups often stop here.
    if !matches.iter().any(|m| matches!(m, Choice::Unique(_))) {
        return matches;
    }
    let owners = best(live_ids.enumerate(), saved_ids);
    settle(matches, |i| owners[i])
}

/// Consume equal identities in their current order. Live restoration
/// additionally requires a single owner accepted by the placement plan.
/// Missing windows are harmless, but a second claim invalidates the order.
pub(super) fn order<'a>(
    saved: &[SessionWindowIdentity],
    current: impl DoubleEndedIterator<Item = Identity<'a>> + ExactSizeIterator + Clone,
    unique_owner: Option<&dyn Fn(usize) -> bool>,
) -> Option<Vec<usize>> {
    let mut used = vec![false; current.len()];
    let mut ordered = Vec::with_capacity(current.len());
    if saved.len().min(current.len()) <= DIRECT_LIMIT {
        for id in saved {
            if unique_owner.is_none() && ordered.len() == used.len() {
                break;
            }
            let before = ordered.len();
            let needle = Identity::from(id);
            for (i, live) in current.clone().enumerate() {
                if (unique_owner.is_none() && used[i]) || live != needle {
                    continue;
                }
                if let Some(eligible) = unique_owner
                    && (ordered.len() != before || used[i] || !eligible(i))
                {
                    return None;
                }
                used[i] = true;
                ordered.push(i);
                if unique_owner.is_none() {
                    break;
                }
            }
        }
    } else {
        // Reverse insertion lets pop() return the first live occurrence.
        // Keep exhausted buckets to distinguish them from missing windows.
        let mut positions = HashMap::<Identity, SmallVec<[usize; 1]>>::with_capacity(current.len());
        for (i, id) in current.enumerate().rev() {
            positions.entry(id).or_default().push(i);
        }
        for identity in saved {
            if let Some(indices) = positions.get_mut(&Identity::from(identity)) {
                if let Some(eligible) = unique_owner
                    && !matches!(indices.as_slice(), [i] if eligible(*i))
                {
                    return None;
                }
                if let Some(index) = indices.pop() {
                    used[index] = true;
                    ordered.push(index);
                }
            }
        }
    }
    ordered.extend((0..used.len()).filter(|&i| !used[i]));
    Some(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occurrence_and_verified_order_agree_across_the_index_threshold() {
        let id = |instance: &str| SessionWindowIdentity {
            class: "应用-Terminal".into(),
            instance: instance.into(),
        };
        for padding in [0, DIRECT_LIMIT] {
            let mut live = vec![id("Other"), id("Shell"), id("Tools")];
            let mut saved = vec![id("tools"), id("SHELL"), id("gone")];
            for i in 0..padding {
                live.push(id(&format!("new-{i}")));
                saved.push(id(&format!("old-{i}")));
            }
            let mut expected = vec![2, 1, 0];
            expected.extend(3..live.len());
            fn current(live: &SessionWindowIdentity) -> Identity<'_> {
                Identity::from(live)
            }
            assert_eq!(
                order(&saved, live.iter().map(current), Some(&|i| i != 0)),
                Some(expected.clone())
            );
            assert!(order(&saved, live.iter().map(current), Some(&|i| i != 2)).is_none());
            saved.push(id("Shell"));
            assert!(order(&saved, live.iter().map(current), Some(&|_| true)).is_none());
            assert_eq!(
                order(&saved, live.iter().map(current), None),
                Some(expected.clone())
            );
            expected.insert(2, live.len());
            live.push(id("shell"));
            assert!(order(&saved, live.iter().map(current), Some(&|_| true)).is_none());
            assert_eq!(
                order(&saved, live.iter().map(current), None),
                Some(expected)
            );
        }
    }
}
