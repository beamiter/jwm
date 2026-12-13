//! Process-wide explicit view choices, with serialized background persistence.
use gtk4::{self as gtk, glib, prelude::*};
use jwm_file_core::{
    FilesViewPreferencePatch, FilesViewPreferences, open_files_state_root, read_files_media_loop,
    read_files_view_preferences, update_files_view_preferences, write_files_media_loop,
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
    static MEDIA: RefCell<MediaPreference> = RefCell::new(MediaPreference::default());
}

#[derive(Default)]
struct MediaPreference {
    current: bool,
    pending: Option<bool>,
    active: bool,
}

fn load(profile: Profile) {
    let media = open_files_state_root(profile.home.as_deref(), profile.state.as_deref(), false)
        .and_then(|root| read_files_media_loop(&root))
        .unwrap_or(false);
    MEDIA.with_borrow_mut(|state| {
        assert!(
            !state.active,
            "cannot reload active media preference writes"
        );
        *state = MediaPreference {
            current: media,
            ..Default::default()
        };
    });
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

/// Current explicit whole-video loop choice, shared by preview panes.
pub(super) fn media_loop() -> bool {
    MEDIA.with_borrow(|state| state.current)
}

/// Called only for an explicit whole-loop toggle. AB loop, seek, source changes,
/// and decoder replacement must never write this preference.
pub(super) fn remember_media_loop(app: &gtk::Application, enabled: bool) {
    let Some(profile) = PREFERENCES.with_borrow(|state| state.profile.clone()) else {
        return;
    };
    let start = MEDIA.with_borrow_mut(|state| {
        state.current = enabled;
        state.pending = Some(enabled);
        if state.active {
            false
        } else {
            state.active = true;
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
            let value =
                MEDIA.with_borrow_mut(|state| state.pending.take().expect("queued loop choice"));
            let profile = profile.clone();
            let result = gtk::gio::spawn_blocking(move || {
                open_files_state_root(profile.home.as_deref(), profile.state.as_deref(), true)
                    .and_then(|root| write_files_media_loop(&root, value))
            })
            .await;
            let again = MEDIA.with_borrow_mut(|state| match result {
                Ok(Ok(())) => {
                    if state.pending.is_some() {
                        true
                    } else {
                        state.active = false;
                        false
                    }
                }
                failure => {
                    eprintln!("JWM Files media loop preference was not saved: {failure:?}");
                    let retry = state.pending.is_some();
                    state.pending = Some(state.pending.unwrap_or(value));
                    if !retry {
                        state.active = false;
                    }
                    retry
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
        && MEDIA.with_borrow(|state| !state.active)
}
