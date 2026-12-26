//! Real keyboard and pointer input is opt-in. GTK-only runs never send
//! events outside the application. Each test names its own Xvfb guard.
use super::{gtk, until};
use crate::bench_ui::wheel_probe::xdotool;
use gtk::prelude::*;

pub(crate) struct PrivateInput<'a> {
    window: &'a gtk::Window,
    display: String,
    id: String,
}

impl<'a> PrivateInput<'a> {
    pub(crate) fn focus(window: &'a gtk::Window, guard: &str) -> Option<Self> {
        let display = std::env::var(guard).ok()?;
        assert!(
            display
                .strip_prefix(':')
                .and_then(|d| d.parse::<u32>().ok())
                .is_some_and(|d| d > 0)
        );
        assert_eq!(std::env::var("DISPLAY").as_deref(), Ok(display.as_str()));
        assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("x11"));
        let pid = std::process::id().to_string();
        let ids = xdotool(&display, &["search", "--onlyvisible", "--pid", &pid]);
        let id = ids
            .lines()
            .find(|id| {
                window.title().as_deref()
                    == Some(xdotool(&display, &["getwindowname", id]).as_str())
            })
            .unwrap_or_else(|| panic!("no X11 window for {:?}", window.title()))
            .to_owned();
        xdotool(&display, &["windowfocus", "--sync", &id]);
        until(|| window.is_active(), "active X11 test window");
        Some(Self {
            window,
            display,
            id,
        })
    }

    pub(crate) fn key(&self, chord: &str) {
        xdotool(&self.display, &["key", "--clearmodifiers", chord]);
    }

    fn location(&self, widget: &impl IsA<gtk::Widget>, x: f32, y: f32) -> (String, String) {
        until(
            || widget.is_mapped() && widget.width() > 0 && widget.height() > 0,
            "mapped control",
        );
        let bounds = widget.compute_bounds(self.window).unwrap();
        let (tx, ty) = self.window.surface_transform();
        let scale = f64::from(self.window.scale_factor());
        let x = (((bounds.x() + bounds.width() * x) as f64 - tx) * scale).round() as i32;
        let y = (((bounds.y() + bounds.height() * y) as f64 - ty) * scale).round() as i32;
        (x.to_string(), y.to_string())
    }

    pub(crate) fn click(&self, widget: &impl IsA<gtk::Widget>) {
        let (x, y) = self.location(widget, 0.5, 0.5);
        xdotool(
            &self.display,
            &["mousemove", "--window", &self.id, &x, &y, "click", "1"],
        );
    }

    pub(crate) fn select_text(&self, widget: &gtk::Label) {
        let (x, y) = self.location(widget, 0.10, 0.14);
        let (end, _) = self.location(widget, 0.45, 0.14);
        // Selection changes on motion. Wait for GTK to finish the drag
        // before a test swaps out the selectable label on the next row.
        let released = std::rc::Rc::new(std::cell::Cell::new(false));
        let observer = gtk::EventControllerLegacy::new();
        observer.set_propagation_phase(gtk::PropagationPhase::Capture);
        observer.connect_event({
            let released = released.clone();
            move |_, event| {
                if event.event_type() == gtk::gdk::EventType::ButtonRelease {
                    released.set(true);
                }
                gtk::glib::Propagation::Proceed
            }
        });
        self.window.add_controller(observer.clone());
        xdotool(
            &self.display,
            &[
                "mousemove",
                "--window",
                &self.id,
                &x,
                &y,
                "mousedown",
                "1",
                "mousemove",
                "--window",
                &self.id,
                &end,
                &y,
                "mouseup",
                "1",
            ],
        );
        until(|| released.get(), "text selection released");
        self.window.remove_controller(&observer);
    }
}
