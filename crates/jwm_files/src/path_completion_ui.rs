//! Address completion runs one directory lookup at a time, outside GTK.
use crate::{
    Shared, TabId, device_release,
    path_completion::{self, Matches, Query},
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, ScanId};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Scope {
    tab: Option<TabId>,
    scan: Option<ScanId>,
    epoch: u64,
    base: PathBuf,
}

impl Scope {
    pub(super) fn comparison(base: PathBuf, scan: Option<ScanId>, epoch: u64) -> Self {
        Self {
            tab: None,
            scan,
            epoch,
            base,
        }
    }
}

#[derive(PartialEq, Eq)]
struct Input {
    text: String,
    scope: Scope,
}

struct Request {
    input: Input,
    query: Query,
}

struct Active {
    input: Rc<Input>,
    cancellation: Cancellation,
}

struct Cycle {
    scope: Scope,
    matches: Matches,
    index: usize,
}

struct Feedback {
    previous: glib::GString,
    shown: String,
}

#[derive(Default)]
struct State {
    active: Option<Active>,
    waiting: Option<Request>,
    cycle: Option<Cycle>,
    feedback: Option<Feedback>,
}

type CurrentScope = dyn Fn(&str) -> Option<Scope>;

pub(super) struct Completion {
    entry: glib::WeakRef<gtk::Entry>,
    status: glib::WeakRef<gtk::Label>,
    scope: Box<CurrentScope>,
    home: PathBuf,
    state: RefCell<State>,
    applying: Cell<bool>,
}

impl Completion {
    fn input(&self) -> Option<Input> {
        let entry = self.entry.upgrade()?;
        let focus =
            gtk::prelude::GtkWindowExt::focus(&entry.root().and_downcast::<gtk::Window>()?)?;
        if !entry.is_mapped()
            || (focus != *entry.upcast_ref::<gtk::Widget>() && !focus.is_ancestor(&entry))
            || entry.selection_bounds().is_some()
        {
            return None;
        }
        let text = entry.text();
        if text.is_empty() || entry.position() as usize != text.chars().count() {
            return None;
        }
        let scope = (self.scope)(&text)?;
        Some(Input {
            text: text.into(),
            scope,
        })
    }

    fn invalidate(&self) {
        if self.applying.get() {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            if let Some(active) = &state.active {
                active.cancellation.cancel();
            }
            state.waiting = None;
            state.cycle = None;
        }
        self.clear_feedback();
    }

    pub(super) fn feedback(&self, text: String) {
        let Some(status) = self.status.upgrade() else {
            return;
        };
        let current = status.text();
        let previous = self
            .state
            .borrow_mut()
            .feedback
            .take()
            .filter(|feedback| feedback.shown == current)
            .map_or(current, |feedback| feedback.previous);
        status.set_text(&text);
        self.state.borrow_mut().feedback = Some(Feedback {
            previous,
            shown: text,
        });
    }

    fn clear_feedback(&self) {
        let feedback = self.state.borrow_mut().feedback.take();
        if let (Some(feedback), Some(status)) = (feedback, self.status.upgrade())
            && feedback.shown == status.text()
        {
            status.set_text(&feedback.previous);
        }
    }

    fn fill(&self, text: &str) {
        if let Some(entry) = self.entry.upgrade() {
            self.applying.set(true);
            entry.set_text(text);
            entry.set_position(-1);
            self.applying.set(false);
        }
    }

    fn apply_cycle(&self, cycle: Cycle) {
        self.fill(&cycle.matches.choices[cycle.index]);
        let count = cycle.matches.choices.len();
        let count = if cycle.matches.has_more {
            format!("{count}+")
        } else {
            count.to_string()
        };
        self.feedback(format!(
            "匹配目录 {}/{} · Tab 下一个，Shift+Tab 上一个。",
            cycle.index + 1,
            count
        ));
        self.state.borrow_mut().cycle = Some(cycle);
    }

    fn tab(self: &Rc<Self>, backward: bool) -> bool {
        let Some(input) = self.input() else {
            return false;
        };
        let cycle = self.state.borrow_mut().cycle.take();
        if let Some(mut cycle) = cycle
            && cycle.scope == input.scope
            && cycle.matches.choices[cycle.index] == input.text
        {
            let count = cycle.matches.choices.len();
            if backward && count == 1 {
                self.state.borrow_mut().cycle = Some(cycle);
                return false;
            }
            cycle.index = if backward {
                (cycle.index + count - 1) % count
            } else {
                (cycle.index + 1) % count
            };
            self.apply_cycle(cycle);
            return true;
        }
        // Reverse completion never starts I/O or captures normal backward focus traversal.
        if backward {
            return false;
        }
        {
            let state = self.state.borrow();
            if state
                .active
                .as_ref()
                .is_some_and(|active| *active.input == input && active.cancellation.check().is_ok())
                || state
                    .waiting
                    .as_ref()
                    .is_some_and(|waiting| waiting.input == input)
            {
                return true;
            }
        }
        let query = match path_completion::query(&input.text, &input.scope.base, &self.home) {
            Ok(Some(query)) => query,
            Ok(None) => return false,
            Err(error) => {
                self.feedback(error.to_owned());
                return true;
            }
        };
        {
            let mut state = self.state.borrow_mut();
            if let Some(active) = &state.active {
                active.cancellation.cancel();
            }
            state.waiting = Some(Request { input, query });
        }
        self.feedback("正在匹配目录…".into());
        self.start();
        true
    }

    fn start(self: &Rc<Self>) {
        let request = {
            let mut state = self.state.borrow_mut();
            if state.active.is_some() {
                return;
            }
            state.waiting.take()
        };
        let Some(Request { input, query }) = request else {
            return;
        };
        if self.input().as_ref() != Some(&input) {
            self.clear_feedback();
            return;
        }
        let parent = query.parent().to_path_buf();
        if device_release::is_preparing(&parent) {
            self.feedback(device_release::PREPARING.into());
            return;
        }
        let input = Rc::new(input);
        let cancellation = Cancellation::default();
        self.state.borrow_mut().active = Some(Active {
            input: input.clone(),
            cancellation: cancellation.clone(),
        });
        let worker = {
            let cancellation = cancellation.clone();
            gio::spawn_blocking(move || path_completion::find(query, &cancellation))
        };
        let current = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = worker.await;
            let Some(current) = current.upgrade() else {
                return;
            };
            current.state.borrow_mut().active.take();
            if cancellation.check().is_ok() {
                if current.input().as_ref() != Some(input.as_ref()) {
                    current.clear_feedback();
                } else if device_release::is_preparing(&parent) {
                    current.feedback(device_release::PREPARING.into());
                } else {
                    match result {
                        Ok(Ok(matches)) => match matches.choices.as_slice() {
                            [] => current.feedback("未找到匹配的目录。".into()),
                            [only] => {
                                current.fill(only);
                                current.clear_feedback();
                            }
                            _ => current.apply_cycle(Cycle {
                                scope: input.scope.clone(),
                                matches,
                                index: 0,
                            }),
                        },
                        Ok(Err(error)) => current.feedback(error),
                        Err(_) => current.feedback("无法完成目录补全。".into()),
                    }
                }
            }
            current.start();
        });
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(active) = &self.state.get_mut().active {
            active.cancellation.cancel();
        }
    }
}

pub(super) fn install(entry: &gtk::Entry, browser: &Shared, home: &Path, status: &gtk::Label) {
    let browser = Rc::downgrade(browser);
    install_scoped(entry, home, status, move |text| {
        let browser = browser.upgrade()?;
        let browser = browser.try_borrow().ok()?;
        if browser.tabs.active().remote.is_some()
            || crate::remote_location::RemoteLocation::parse(text).is_some()
        {
            return None;
        }
        Some(Scope {
            tab: Some(browser.tabs.active_id()),
            scan: browser.pending.as_ref().map(|(scan, _)| *scan),
            epoch: browser.comparison_scan_epoch,
            base: browser.requested_destination().path().to_path_buf(),
        })
    });
}

/// Each pane supplies its own navigation identity. The controller owns the
/// worker, cycle, focus and feedback lifetime for exactly one address field.
pub(super) fn install_scoped(
    entry: &gtk::Entry,
    home: &Path,
    status: &gtk::Label,
    scope: impl Fn(&str) -> Option<Scope> + 'static,
) -> Rc<Completion> {
    let completion = Rc::new(Completion {
        entry: entry.downgrade(),
        status: status.downgrade(),
        scope: Box::new(scope),
        home: home.to_path_buf(),
        state: RefCell::new(State::default()),
        applying: Cell::new(false),
    });
    let invalidate = {
        let completion = completion.clone();
        move |_: &gtk::Entry| completion.invalidate()
    };
    entry.connect_changed(invalidate.clone());
    entry.connect_cursor_position_notify(invalidate.clone());
    entry.connect_selection_bound_notify(invalidate.clone());
    entry.connect_unmap(invalidate.clone());
    entry.connect_activate(invalidate);
    let focus = gtk::EventControllerFocus::new();
    focus.connect_leave({
        let completion = completion.clone();
        move |_| completion.invalidate()
    });
    entry.add_controller(focus);
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    #[cfg(test)]
    keys.set_property("name", "jwm-files-location-completion-keys");
    let controller = completion.clone();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
        let handled = if key == gdk::Key::Tab && modifiers.is_empty() {
            completion.tab(false)
        } else if matches!(key, gdk::Key::ISO_Left_Tab | gdk::Key::Tab)
            && modifiers == gdk::ModifierType::SHIFT_MASK
        {
            completion.tab(true)
        } else {
            false
        };
        if handled {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    entry.add_controller(keys);
    controller
}
