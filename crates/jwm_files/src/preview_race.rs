//! Opt-in flight recorder for the private X11 Quick Preview regression pilot.
//! A fresh exclusive file is allocated and mapped before starting GTK. The
//! harness reads it after reaping the process, including after SIGKILL.
use gtk4::{self as gtk, glib, glib::translate::IntoGlib, prelude::*};
use std::{
    fs::OpenOptions,
    io::{self, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

const CAPACITY: usize = 4096;
const WORDS: usize = 8;
const RECORD_BYTES: usize = WORDS * size_of::<u64>();
const FILE_BYTES: usize = (1 + CAPACITY) * RECORD_BYTES;

static WORD_BUFFER: OnceLock<&'static [AtomicU64]> = OnceLock::new();
static NEXT_WINDOW: AtomicU64 = AtomicU64::new(1);

// Wire format v1. The Python decoder assigns names to the numeric fields.
#[repr(u64)]
pub(crate) enum Event {
    WindowKey = 1,
    PrimaryKey = 2,
    WindowFocus = 3,
    Selection = 4,
    Items = 5,
    Action = 6,
    Cursor = 7,
    Present = 8,
    Requested = 9,
    CloseRequest = 10,
    Destroy = 11,
    Reset = 12,
    WorkerStart = 13,
    WorkerEnd = 14,
    Stale = 15,
    Accepted = 16,
    ImageBound = 17,
    PopupKey = 18,
    Dismiss = 19,
    WindowLifecycle = 20,
    KeyRelease = 21,
    ParentGone = 22,
    RequestCause = 23,
}

#[repr(u64)]
pub(crate) enum RequestCause {
    Open = 1,
    Previous = 2,
    Next = 3,
    ViewportUpgrade = 4,
    SizeToggle = 5,
}

fn map_file(path: &Path) -> io::Result<&'static [AtomicU64]> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    // Allocate backing storage up front (including on tmpfs) and avoid a
    // sparse write fault for every new page while the test sends input.
    file.write_all(&vec![0; FILE_BYTES])?;
    // SAFETY: the new file has FILE_BYTES allocated and we own its only
    // writable mapping. The pilot never truncates it while the app is alive.
    let address = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            FILE_BYTES,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if address == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: page alignment suffices for AtomicU64, zero is valid, and
    // the mapping lives for this process's lifetime. No ordinary writes or
    // in-process aliases access the mapped bytes once this slice exists.
    let words = unsafe {
        std::slice::from_raw_parts(address.cast::<AtomicU64>(), FILE_BYTES / size_of::<u64>())
    };
    // Touch the writable mapping itself as well as its backing file before
    // GTK starts. Each slot begins with a zero (unpublished) sequence.
    for sequence in words.iter().step_by(WORDS) {
        sequence.store(0, Ordering::Relaxed);
    }
    for (index, value) in [
        u64::from_ne_bytes(*b"JWMRACE1"),
        1,
        RECORD_BYTES as u64,
        CAPACITY as u64,
    ]
    .into_iter()
    .enumerate()
    {
        words[index].store(value, Ordering::Relaxed);
    }
    Ok(words)
}

pub(crate) fn init() {
    if let Some(path) = std::env::var_os("JWM_FILE_PREVIEW_RACE_FILE") {
        match map_file(Path::new(&path)) {
            Ok(words) => {
                let _ = WORD_BUFFER.set(words);
            }
            Err(error) => eprintln!("cannot initialize Quick Preview race recorder: {error}"),
        }
    }
}

pub(crate) fn record<const N: usize>(event: Event, fields: impl FnOnce() -> [u64; N]) {
    const { assert!(N <= WORDS - 3) }
    let Some(words) = WORD_BUFFER.get() else {
        return;
    };
    // The shared reservation count keeps even trailing interrupted slots visible.
    let index = words[5].fetch_add(1, Ordering::Relaxed);
    if index >= CAPACITY as u64 {
        words[4].fetch_add(1, Ordering::Relaxed);
        return;
    }
    let slot = &words[(1 + index as usize) * WORDS..][..WORDS];
    // On Linux GTime uses CLOCK_MONOTONIC, also used by the Python pilot.
    // Units are ns. GLib supplies timestamps at microsecond resolution.
    let ns = glib::monotonic_time() as u64 * 1000;
    slot[1].store(ns, Ordering::Relaxed);
    slot[2].store(event as u64, Ordering::Relaxed);
    for (dest, value) in slot[3..].iter().zip(fields()) {
        dest.store(value, Ordering::Relaxed);
    }
    // An interrupted write leaves a zero sequence marker. No slot is reused.
    slot[0].store(index + 1, Ordering::Release);
}

pub(crate) fn window_cookie() -> u64 {
    if WORD_BUFFER.get().is_some() {
        NEXT_WINDOW.fetch_add(1, Ordering::Relaxed)
    } else {
        0
    }
}

// Restrict the opt-in artifact to shortcut/navigation keys used by the pilot.
fn pilot_key(key: gtk::gdk::Key) -> bool {
    use gtk::gdk::Key;
    matches!(
        key,
        Key::Escape | Key::space | Key::Home | Key::Down | Key::Page_Up | Key::Page_Down
    )
}

pub(crate) fn primary_key(key: gtk::gdk::Key, code: u32, modifiers: gtk::gdk::ModifierType) {
    if WORD_BUFFER.get().is_some() && pilot_key(key) {
        record(Event::PrimaryKey, || {
            [key.into_glib().into(), code.into(), modifiers.bits().into()]
        });
    }
}

pub(crate) fn popup_key(
    cookie: u64,
    key: gtk::gdk::Key,
    code: u32,
    modifiers: gtk::gdk::ModifierType,
    generation: impl FnOnce() -> u64,
) {
    if cookie != 0 && pilot_key(key) {
        record(Event::PopupKey, || {
            [
                cookie,
                key.into_glib().into(),
                code.into(),
                modifiers.bits().into(),
                generation(),
            ]
        });
    }
}

fn focus_kind(window: &gtk::Window) -> u64 {
    let Some(mut widget) = GtkWindowExt::focus(window) else {
        return 0;
    };
    loop {
        if widget.is::<gtk::ListView>() {
            return 1;
        }
        if widget.is::<gtk::GridView>() {
            return 2;
        }
        if widget.is::<gtk::Editable>() {
            return 3;
        }
        if widget.is::<gtk::Button>() {
            return 4;
        }
        let Some(parent) = widget.parent() else {
            return 5;
        };
        widget = parent;
    }
}

pub(crate) fn observe_window(window: &gtk::Window, cookie: u64, role: u64) {
    if cookie == 0 {
        return;
    }
    for property in ["is-active", "focus-widget"] {
        window.connect_notify_local(Some(property), move |window, _| {
            record(Event::WindowFocus, || {
                [cookie, role, window.is_active().into(), focus_kind(window)]
            });
        });
    }
    window.connect_map(move |_| record(Event::WindowLifecycle, || [cookie, role, 1]));
    window.connect_unmap(move |_| record(Event::WindowLifecycle, || [cookie, role, 0]));
    // Observe at window capture even if GTK routed the key outside the list.
    // Legacy delivers the existing GDK event without an IM context or grab.
    let observer = gtk::EventControllerLegacy::new();
    observer.set_propagation_phase(gtk::PropagationPhase::Capture);
    observer.connect_event(move |_, event| {
        if let Some(key) = event.downcast_ref::<gtk::gdk::KeyEvent>()
            && pilot_key(key.keyval())
        {
            let kind = match key.event_type() {
                gtk::gdk::EventType::KeyPress => Event::WindowKey,
                gtk::gdk::EventType::KeyRelease => Event::KeyRelease,
                _ => return glib::Propagation::Proceed,
            };
            record(kind, || {
                [
                    cookie,
                    key.keyval().into_glib().into(),
                    key.keycode().into(),
                    key.modifier_state().bits().into(),
                    key.time().into(),
                ]
            });
        }
        glib::Propagation::Proceed
    });
    window.add_controller(observer);
}
