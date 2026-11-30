//! Process-wide explicit view choices, with serialized background persistence.
use gtk4::{self as gtk, glib, prelude::*};
use jwm_file_core::{
    FilesViewPreferencePatch, FilesViewPreferences, open_files_state_root,
    read_files_view_preferences, update_files_view_preferences,
};
use std::{cell::RefCell, io, path::PathBuf};

#[derive(Clone)]
struct Profile {
    home: Option<PathBuf>,
    state: Option<PathBuf>,
}

#[derive(Default)]
struct Preferences {
    profile: Option<Profile>,
    current: FilesViewPreferences,
    pending: Option<FilesViewPreferencePatch>,
    active: bool,
}

thread_local! {
    static PREFERENCES: RefCell<Preferences> = RefCell::new(Preferences::default());
}

fn load(profile: Profile) {
    let stored = open_files_state_root(profile.home.as_deref(), profile.state.as_deref(), false)
        .and_then(|root| read_files_view_preferences(&root));
    let current = match stored {
        Ok(preferences) => preferences,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                eprintln!("JWM Files view preferences were not loaded: {error}");
            }
            FilesViewPreferences::default()
        }
    };
    PREFERENCES.with(|preferences| {
        let mut preferences = preferences.borrow_mut();
        assert!(
            !preferences.active,
            "cannot reload active view preference writes"
        );
        *preferences = Preferences {
            profile: Some(profile),
            current,
            ..Preferences::default()
        };
    });
}

pub(super) fn initialize() {
    if PREFERENCES.with(|preferences| preferences.borrow().profile.is_some()) {
        return;
    }
    load(Profile {
        home: std::env::var_os("HOME").map(PathBuf::from),
        state: std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
    });
}

pub(super) fn current() -> FilesViewPreferences {
    PREFERENCES.with(|preferences| preferences.borrow().current)
}

pub(super) fn remember(app: &gtk::Application, patch: FilesViewPreferencePatch) {
    let start = PREFERENCES.with(|preferences| {
        let mut preferences = preferences.borrow_mut();
        // Native tests which bypass main's explicit initialization must never
        // infer a real user's profile merely by activating a window action.
        if preferences.profile.is_none() || patch == FilesViewPreferencePatch::default() {
            return false;
        }
        preferences.current = patch.apply(preferences.current);
        preferences.pending = Some(
            preferences
                .pending
                .map_or(patch, |older| older.merge(patch)),
        );
        if preferences.active {
            false
        } else {
            preferences.active = true;
            true
        }
    });
    if !start {
        return;
    }
    let hold = app.hold();
    glib::spawn_future_local(async move {
        let _hold_until_flushed = hold;
        loop {
            let (profile, patch) = PREFERENCES.with(|preferences| {
                let mut preferences = preferences.borrow_mut();
                (
                    preferences.profile.clone().unwrap(),
                    preferences.pending.take().unwrap(),
                )
            });
            let (send, receive) = futures_channel::oneshot::channel();
            let spawned = std::thread::Builder::new()
                .name("jwm-files-view-preferences".into())
                .spawn(move || {
                    let result = open_files_state_root(
                        profile.home.as_deref(),
                        profile.state.as_deref(),
                        true,
                    )
                    .and_then(|root| update_files_view_preferences(&root, patch));
                    let _ = send.send(result);
                });
            let result = match spawned {
                Ok(_) => receive.await.unwrap_or_else(|_| {
                    Err(io::Error::other(
                        "view preference worker stopped before replying",
                    ))
                }),
                Err(error) => Err(error),
            };
            let again = PREFERENCES.with(|preferences| {
                let mut preferences = preferences.borrow_mut();
                match result {
                    Ok(stored) => {
                        // A newer explicit choice can arrive while an older
                        // patch is on disk. Its fields always win locally.
                        preferences.current = preferences
                            .pending
                            .map_or(stored, |newer| newer.apply(stored));
                        if preferences.pending.is_some() {
                            true
                        } else {
                            preferences.active = false;
                            false
                        }
                    }
                    Err(error) => {
                        eprintln!("JWM Files view preferences were not saved: {error}");
                        let newer = preferences.pending.take();
                        preferences.pending = Some(newer.map_or(patch, |newer| patch.merge(newer)));
                        // Keep the dirty choice and its in-memory value. A
                        // later explicit edit may retry; an isolated failure
                        // must not become an unbounded background retry loop.
                        if newer.is_some() {
                            true
                        } else {
                            preferences.active = false;
                            false
                        }
                    }
                }
            });
            if !again {
                break;
            }
        }
    });
}

#[cfg(test)]
pub(super) fn initialize_for_test(home: Option<PathBuf>, state: Option<PathBuf>) {
    load(Profile { home, state });
}

#[cfg(test)]
pub(super) fn is_idle() -> bool {
    PREFERENCES.with(|preferences| !preferences.borrow().active)
}
