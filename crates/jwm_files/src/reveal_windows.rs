//! Find ready windows and witnessed tabs for external file-manager requests.
use crate::{RevealRequest, Shared, navigation::TabRevealDirectory, tabs::TabId};
use gtk4::{self as gtk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::{Rc, Weak},
};

thread_local! { static WINDOWS: RefCell<Vec<Weak<Registered>>> = const { RefCell::new(Vec::new()) }; }

type Background = (TabId, TabRevealDirectory, String);

struct Registered {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    state: Weak<RefCell<crate::Browser>>,
    busy: Rc<Cell<usize>>,
    reveal: Box<dyn Fn(RevealRequest, Option<Background>)>,
    closed: Cell<bool>,
}
#[derive(Clone)]
enum Location {
    Active,
    Background(TabId, TabRevealDirectory),
}
#[derive(Clone)]
pub(super) struct Target {
    registered: Rc<Registered>,
    location: Location,
}
impl Target {
    pub(super) fn present(&self, startup: &str) {
        if self.registered.closed.get() || !matches!(self.location, Location::Active) {
            return;
        }
        if let Some(window) = self.registered.window.upgrade() {
            if !startup.is_empty() {
                window.set_startup_id(startup);
            }
            window.present();
        }
    }
    pub(super) fn submit(&self, request: RevealRequest, startup: &str) {
        if self.registered.closed.get() {
            return;
        }
        match &self.location {
            Location::Active => {
                (self.registered.reveal)(request, None);
                self.present(startup);
            }
            Location::Background(id, directory) => (self.registered.reveal)(
                request,
                Some((*id, directory.clone(), startup.to_owned())),
            ),
        }
    }
}

pub(super) fn register(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    busy: &Rc<Cell<usize>>,
    reveal: impl Fn(RevealRequest, Option<Background>) + 'static,
) {
    let registered = Rc::new(Registered {
        window: window.downgrade(),
        state: Rc::downgrade(state),
        busy: busy.clone(),
        reveal: Box::new(reveal),
        closed: Cell::new(false),
    });
    WINDOWS.with_borrow_mut(|windows| {
        windows.retain(|window| window.strong_count() != 0);
        windows.push(Rc::downgrade(&registered));
    });
    window.connect_close_request({
        let registered = registered.clone();
        move |_| {
            registered.closed.set(true);
            glib::Propagation::Proceed
        }
    });
    window.connect_destroy(move |_| {
        registered.closed.set(true);
    });
}
fn has_modal(window: &gtk::ApplicationWindow) -> bool {
    gtk::Window::list_toplevels().into_iter().any(|widget| {
        let Ok(modal) = widget.downcast::<gtk::Window>() else {
            return false;
        };
        if !modal.is_visible() || !modal.is_modal() {
            return false;
        }
        let mut parent = modal.transient_for();
        while let Some(current) = parent {
            if current == *window.upcast_ref::<gtk::Window>() {
                return true;
            }
            parent = current.transient_for();
        }
        false
    })
}
impl Registered {
    fn ready(&self, window: &gtk::Window) -> bool {
        if self.closed.get() || !window.is_visible() || !window.is_mapped() || self.busy.get() != 0
        {
            return false;
        }
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let state = state.borrow();
        state.parent.is_some()
            && state.pending.is_none()
            && !state.dialog_open
            && state.mutation.is_none()
            && state.activation.is_none()
            && !state.transfer_queue.has_work()
            && self
                .window
                .upgrade()
                .is_some_and(|window| !has_modal(&window))
    }
    fn active_matches(&self, path: &Path) -> bool {
        self.state
            .upgrade()
            .is_some_and(|state| state.borrow().path() == path)
    }
    fn background(&self, path: &Path) -> Option<(TabId, TabRevealDirectory)> {
        let state = self.state.upgrade()?;
        let state = state.borrow();
        let active = state.tabs.active_id();
        state
            .tabs
            .iter()
            .filter(|(id, current)| *id != active && *current == path)
            .find_map(|(id, _)| {
                let tab = state.tabs.tab(id)?;
                let directory = if let Some(directory) = &tab.first_open {
                    TabRevealDirectory::Deferred(directory.clone())
                } else {
                    TabRevealDirectory::Visited(tab.observed_directory.clone()?)
                };
                (directory.path() == path).then_some((id, directory))
            })
    }
}
fn ready_windows(app: &gtk::Application) -> Vec<Rc<Registered>> {
    let registered =
        WINDOWS.with_borrow(|windows| windows.iter().filter_map(Weak::upgrade).collect::<Vec<_>>());
    let active = app.active_window();
    let mut windows = app.windows();
    if let Some(index) = windows
        .iter()
        .position(|window| Some(window) == active.as_ref())
    {
        let active = windows.remove(index);
        windows.insert(0, active);
    }
    windows
        .into_iter()
        .filter_map(|window| {
            registered
                .iter()
                .find(|registered| {
                    registered.window.upgrade().is_some_and(|candidate| {
                        candidate.upcast_ref::<gtk::Window>() == &window
                            && registered.ready(&window)
                    })
                })
                .cloned()
        })
        .collect()
}

/// ShowFolders retains active-tab-only reuse.
pub(super) fn find(app: &gtk::Application, path: &Path) -> Option<Target> {
    ready_windows(app)
        .into_iter()
        .find(|registered| registered.active_matches(path))
        .map(|registered| Target {
            registered,
            location: Location::Active,
        })
}

/// Give all active matches priority before considering any background tab.
/// Each existing window can serve at most one parent group in this request.
pub(super) fn find_items(app: &gtk::Application, paths: &[&Path]) -> Vec<Option<Target>> {
    let windows = ready_windows(app);
    let mut claimed = vec![false; windows.len()];
    let mut targets = vec![None; paths.len()];
    for (position, path) in paths.iter().enumerate() {
        if let Some((index, registered)) = windows
            .iter()
            .enumerate()
            .find(|(index, registered)| !claimed[*index] && registered.active_matches(path))
        {
            claimed[index] = true;
            targets[position] = Some(Target {
                registered: registered.clone(),
                location: Location::Active,
            });
        }
    }
    let background = paths
        .iter()
        .enumerate()
        .map(|(position, path)| {
            if targets[position].is_some() {
                return Vec::new();
            }
            windows
                .iter()
                .enumerate()
                .filter(|(index, _)| !claimed[*index])
                .filter_map(|(index, registered)| {
                    registered
                        .background(path)
                        .map(|(id, directory)| (index, id, directory))
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let candidates = background
        .iter()
        .map(|matches| {
            matches
                .iter()
                .map(|(index, _, _)| *index)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    for (position, assigned) in assign_background(&candidates, &claimed)
        .into_iter()
        .enumerate()
    {
        let Some(index) = assigned else {
            continue;
        };
        let (_, id, directory) = background[position]
            .iter()
            .find(|(candidate, _, _)| *candidate == index)
            .expect("assignment uses a witnessed candidate");
        targets[position] = Some(Target {
            registered: windows[index].clone(),
            location: Location::Background(*id, directory.clone()),
        });
    }
    targets
}

// At most WINDOW_LIMIT windows and parent groups reach this planner. Active
// assignments are fixed; an augmenting path can only move background owners.
fn assign_background(candidates: &[Vec<usize>], claimed: &[bool]) -> Vec<Option<usize>> {
    fn assign(
        group: usize,
        candidates: &[Vec<usize>],
        claimed: &[bool],
        owners: &mut [Option<usize>],
        seen: &mut [bool],
    ) -> bool {
        // Keep natural window order whenever an unclaimed candidate is free.
        for &window in &candidates[group] {
            if !claimed[window] && !seen[window] && owners[window].is_none() {
                owners[window] = Some(group);
                return true;
            }
        }
        for &window in &candidates[group] {
            if claimed[window] || seen[window] {
                continue;
            }
            seen[window] = true;
            if let Some(previous) = owners[window]
                && assign(previous, candidates, claimed, owners, seen)
            {
                owners[window] = Some(group);
                return true;
            }
        }
        false
    }
    let mut owners = vec![None; claimed.len()];
    for group in 0..candidates.len() {
        assign(
            group,
            candidates,
            claimed,
            &mut owners,
            &mut vec![false; claimed.len()],
        );
    }
    let mut assigned = vec![None; candidates.len()];
    for (window, group) in owners.into_iter().enumerate() {
        if let Some(group) = group {
            assigned[group] = Some(window);
        }
    }
    assigned
}

#[cfg(test)]
mod tests {
    use super::assign_background;

    #[test]
    fn background_assignment_avoids_the_greedy_window_trap() {
        assert_eq!(
            assign_background(&[vec![0, 1], vec![1, 2], vec![0]], &[false, false, false]),
            [Some(1), Some(2), Some(0)]
        );
        assert_eq!(
            assign_background(&[vec![0, 1], vec![0]], &[false, false]),
            [Some(1), Some(0)]
        );
        assert_eq!(
            assign_background(&[vec![0, 1], vec![0, 2], vec![1]], &[false, false, false]),
            [Some(0), Some(2), Some(1)]
        );
    }
    #[test]
    fn background_assignment_preserves_active_claims_and_free_window_order() {
        assert_eq!(
            assign_background(&[vec![0, 1], vec![0, 2]], &[true, false, false]),
            [Some(1), Some(2)]
        );
        assert_eq!(
            assign_background(&[vec![0, 1], vec![0, 1]], &[false, false]),
            [Some(0), Some(1)]
        );
        assert_eq!(
            assign_background(&[vec![0], vec![0]], &[true]),
            [None, None]
        );
    }
}
