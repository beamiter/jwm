//! Project a source inventory into the requested order and filter. Large
//! projections yield between batches so a new request can discard the work.
mod order;
use super::{
    FileCategory, Preferences, SortOrder, SourceChange, SourceFile, View, catalog::FilenameQuery,
    project_path,
};
use gtk4::glib;
use order::Sort;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

#[cfg(test)]
thread_local! {
    static PARTIAL_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PARTIAL_SORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(super) fn take_partial_rows() -> usize {
    PARTIAL_ROWS.with(std::cell::Cell::take)
}

#[cfg(test)]
pub(super) fn take_partial_sort() -> bool {
    PARTIAL_SORT.with(std::cell::Cell::take)
}

type Rows = [Vec<usize>; 2];
const SLICE: usize = 1024;
const BUDGET: Duration = Duration::from_millis(2);

#[derive(Clone)]
pub(super) struct Order {
    pub(super) by: SortOrder,
    positions: Rc<Vec<usize>>,
}

#[derive(Default)]
pub(super) struct Matches {
    pub(super) order: Option<Order>,
    pub(super) counts: [[usize; FileCategory::ALL.len()]; 2],
    pub(super) tracked_total: usize,
    pub(super) selected: Option<usize>,
    pub(super) rows: Rows,
}

struct Task {
    query: FilenameQuery,
    now: SystemTime,
    next: usize,
    sort: Option<Sort>,
    found: Matches,
    projects: Option<BTreeMap<PathBuf, Rows>>,
}

impl Task {
    fn new(settings: &Preferences, cached: Option<&Order>) -> Self {
        let order = cached.filter(|order| order.by == settings.order).cloned();
        // The scan already returns RecentlyAdded. Other orders operate on
        // row numbers only, so a cancelled sort cannot disturb the old page.
        let needs_sort = settings.order != SortOrder::RecentlyAdded && order.is_none();
        Self {
            query: FilenameQuery::new(&settings.filter),
            now: SystemTime::now(),
            next: 0,
            sort: needs_sort.then(Sort::default),
            found: Matches {
                order,
                ..Matches::default()
            },
            projects: (settings.layout == "grouped").then(BTreeMap::new),
        }
    }

    fn scan(&mut self, files: &[SourceFile], settings: &Preferences, end: usize) {
        for rank in self.next..end {
            let index = self
                .found
                .order
                .as_ref()
                .map_or(rank, |order| order.positions[rank]);
            let file = &files[index];
            let tracked = usize::from(file.git_tracked);
            self.found.tracked_total += tracked;
            if !settings.scope.matches(file, self.now) || !self.query.matches(file) {
                continue;
            }
            let marked = match settings.mark_filter.as_str() {
                "starred" => file.mark.starred || file.project_mark.starred,
                "noted" => !file.mark.note.is_empty() || !file.project_mark.note.is_empty(),
                "important" | "todo" | "done" => {
                    file.mark.label.id() == settings.mark_filter
                        || file.project_mark.label.id() == settings.mark_filter
                }
                _ => true,
            };
            if !marked {
                continue;
            }
            let counts = &mut self.found.counts[tracked];
            counts[FileCategory::All as usize] += 1;
            counts[file.category as usize] += 1;
            if !settings.kind.matches(file) {
                continue;
            }
            // Resolve the native path during the bounded pass. Committing
            // the view then only needs to look up a number in the result.
            if self.found.selected.is_none() && settings.selected.as_ref() == Some(&file.full) {
                self.found.selected = Some(index);
            }
            // Preserve inventory order within each project. Grouping during
            // the scan avoids one final directory-sized sort on GTK.
            let rows = if let Some(projects) = &mut self.projects {
                let key = project_path(file).unwrap_or(&file.root);
                if let Some(rows) = projects.get_mut(key) {
                    rows
                } else {
                    projects.entry(key.to_owned()).or_default()
                }
            } else {
                &mut self.found.rows
            };
            rows[tracked].push(index);
        }
        self.next = end;
    }

    fn step(&mut self, files: &[SourceFile], settings: &Preferences) -> bool {
        let started = Instant::now();
        if let Some(sort) = &mut self.sort {
            for _ in 0..SLICE / order::BLOCK {
                if let Some(positions) = sort.advance(files.len(), |a, b| {
                    super::catalog::compare_files(&files[a], &files[b], settings.order)
                }) {
                    self.found.order = Some(Order {
                        by: settings.order,
                        positions: Rc::new(positions),
                    });
                    self.sort = None;
                    break;
                }
                if started.elapsed() >= BUDGET {
                    break;
                }
            }
            return false;
        }
        let end = (self.next + SLICE).min(files.len());
        while self.next < end {
            self.scan(files, settings, (self.next + 64).min(end));
            if started.elapsed() >= BUDGET {
                break;
            }
        }
        if self.next < files.len() {
            return false;
        }
        let Some(projects) = self.projects.as_mut() else {
            return true;
        };
        // A wide tree can have a different project for every file. Drain
        // those groups in order, giving input a chance to cancel this phase.
        for group in 0..SLICE {
            if group % 64 == 0 && started.elapsed() >= BUDGET {
                break;
            }
            let Some((_, rows)) = projects.pop_first() else {
                return true;
            };
            for (all, rows) in self.found.rows.iter_mut().zip(rows) {
                if all.is_empty() {
                    *all = rows;
                } else {
                    all.extend(rows);
                }
            }
        }
        projects.is_empty()
    }

    fn finish(&mut self) -> Matches {
        std::mem::take(&mut self.found)
    }
}

pub(super) fn project(
    files: &[SourceFile],
    settings: &Preferences,
    cached: Option<&Order>,
) -> Matches {
    let mut task = Task::new(settings, cached);
    while !task.step(files, settings) {}
    task.finish()
}

impl View {
    pub(super) fn queue_source_filter(self: &Rc<Self>, delay: Duration, change: SourceChange) {
        let pane = &self.source_browser;
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(delay, move || {
            let Some(view) = weak.upgrade() else { return };
            let pane = &view.source_browser;
            pane.filter_timer.take();
            let Some(state) = view.current().filter(|s| s.shows_source_files()) else {
                pane.set_results_ready(true);
                return;
            };
            let tab = view.displayed.get();
            let settings = state.source_preferences;
            let mut task = Task::new(&settings, pane.order.borrow().as_ref());
            // The pane owns exactly one timer or idle source. Every mutation
            // that replaces/reorders the inventory cancels it synchronously.
            let source = glib::idle_add_local(move || {
                let Some(view) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let pane = &view.source_browser;
                if !task.step(&pane.files.borrow(), &settings) {
                    #[cfg(test)]
                    {
                        PARTIAL_ROWS.with(|rows| rows.set(task.next));
                        PARTIAL_SORT.with(|sort| sort.set(task.sort.is_some()));
                    }
                    return glib::ControlFlow::Continue;
                }
                pane.filter_timer.take();
                if view.displayed.get() == tab
                    && let Some(state) = view.current()
                    && state.shows_source_files()
                    && state.source_preferences.same_projection(&settings)
                {
                    view.render_source_matches(state, task.finish(), change);
                }
                if !pane.filter_pending() {
                    pane.set_results_ready(true);
                }
                glib::ControlFlow::Break
            });
            pane.filter_timer.replace(Some(source));
        });
        if let Some(previous) = pane.filter_timer.replace(Some(timer)) {
            previous.remove();
        } else {
            pane.set_results_ready(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ui::source_browser::catalog::scan_roots;
    use jwm_file_core::Cancellation;
    use jwm_knowledge::{local_source, store::Root};
    use std::{fs, sync::Arc};

    #[test]
    fn wide_project_groups_yield_before_committing_both_tracking_modes() {
        let settings = Preferences {
            layout: "grouped".to_owned(),
            ..Preferences::default()
        };
        let mut task = Task::new(&settings, None);
        let count = SLICE * 4 + 17;
        for index in (0..count).rev() {
            task.projects.as_mut().unwrap().insert(
                PathBuf::from(format!("project-{index:06}")),
                [vec![index], vec![index + count]],
            );
        }
        assert!(!task.step(&[], &settings));
        assert!(task.found.rows[0].len() <= SLICE);
        while !task.step(&[], &settings) {
            let ready = task.found.rows[0].len();
            assert!(ready < count);
            assert_eq!(task.found.rows[1].len(), ready);
        }
        let [untracked, tracked] = task.finish().rows;
        assert!(untracked.into_iter().eq(0..count));
        assert!(tracked.into_iter().eq(count..2 * count));
    }

    #[test]
    fn sliced_grouped_matches_preserve_order_counts_and_both_tracking_modes() {
        let root = std::env::temp_dir().join(format!(
            "jwm-filter-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        for relative in [
            "z/needle-2.txt",
            "z/needle-1.txt",
            "alpha/needle.txt",
            "needle.txt",
            "alpha/other.txt",
            "alpha/needle.md",
        ] {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "report").unwrap();
        }
        let grant = Root {
            path: root.clone(),
            identity: local_source::root_identity(&root)
                .unwrap()
                .key_bytes()
                .to_vec(),
        };
        let records = scan_roots(&[grant], &[], &Cancellation::default())
            .unwrap()
            .files;
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(records.len(), 6);
        let mut files = Vec::new();
        for i in 0..400 {
            for mut file in records.iter().cloned() {
                file.git_tracked = i % 2 != 0;
                if file.relative.ends_with("other.txt") {
                    Arc::make_mut(&mut file.mark).note = "Needle".to_owned();
                }
                files.push(file);
            }
        }
        let settings = Preferences {
            filter: "NEEDLE".to_owned(),
            kind: FileCategory::Text,
            layout: "grouped".to_owned(),
            ..Preferences::default()
        };
        let mut task = Task::new(&settings, None);
        let mut steps = 0;
        loop {
            let start = task.next;
            let done = task.step(&files, &settings);
            assert!(task.next - start <= SLICE);
            assert!(task.next > start || task.next == files.len());
            steps += 1;
            if done {
                break;
            }
        }
        assert!(steps >= 3);
        let matches = task.finish();
        assert_eq!(matches.tracked_total, 1200);
        for tracked in [false, true] {
            let side = usize::from(tracked);
            assert_eq!(matches.counts[side][FileCategory::All as usize], 1200);
            assert_eq!(matches.counts[side][FileCategory::Text as usize], 1000);
            assert_eq!(matches.counts[side][FileCategory::Markdown as usize], 200);
            let mut positions: Vec<_> = files
                .iter()
                .enumerate()
                .filter(|(_, file)| {
                    file.git_tracked == tracked && file.category == FileCategory::Text
                })
                .map(|(index, _)| index)
                .collect();
            positions.sort_by_cached_key(|&index| project_path(&files[index]).unwrap_or(&root));
            assert_eq!(matches.rows[side], positions);
        }

        let mut scoped = settings;
        scoped.scope.folder = Some(root.join("alpha"));
        scoped.mark_filter = "noted".to_owned();
        scoped.layout = "list".to_owned();
        let filtered = project(&files, &scoped, None);
        for positions in filtered.rows {
            assert_eq!(positions.len(), 200);
            assert!(positions.windows(2).all(|w| w[0] < w[1]));
            assert!(
                positions
                    .iter()
                    .all(|&i| files[i].relative.ends_with("other.txt"))
            );
        }
        let by_name = Preferences {
            order: SortOrder::Name,
            ..Preferences::default()
        };
        let mut cancelled = Task::new(&by_name, None);
        assert!(!cancelled.step(&files, &by_name));
        assert!(cancelled.sort.is_some());
        assert_eq!(cancelled.next, 0);
        drop(cancelled);
        let sorted = project(&files, &by_name, None);
        let cached = sorted.order.as_ref().unwrap();
        let mut permutation = (*cached.positions).clone();
        permutation.sort_unstable();
        assert!(permutation.into_iter().eq(0..files.len()));
        assert!(cached.positions.windows(2).all(|pair| {
            super::super::catalog::compare_files(&files[pair[0]], &files[pair[1]], SortOrder::Name)
                .is_le()
        }));
        let reused = Task::new(&by_name, Some(cached));
        assert!(reused.sort.is_none());
        assert!(Rc::ptr_eq(
            &cached.positions,
            &reused.found.order.unwrap().positions
        ));
        let by_priority = Preferences {
            order: SortOrder::CollectedFirst,
            ..Preferences::default()
        };
        let replaced = Task::new(&by_priority, Some(cached));
        assert!(replaced.sort.is_some() && replaced.found.order.is_none());
        let scan_order = Task::new(&Preferences::default(), Some(cached));
        assert!(scan_order.sort.is_none() && scan_order.found.order.is_none());
    }
}
