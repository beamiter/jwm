//! X11 capture and bounded touch input for one paired browser.
//!
//! The host chooses the display and area. Phone coordinates are relative
//! to the visible image, never root pixels or X11 keycodes.

use super::RemoteResult;
use super::frame::BoundedPayloadWriter;
use super::protocol::MAX_PAYLOAD_LEN;
use super::x11_capture::{
    CaptureArea, CaptureImageRecycler, CaptureOutcome, CaptureRegion, CaptureSource, CapturedFrame,
    ScalingPolicy, X11Capture, open_display, resolve_capture_area,
};
use super::x11_input::{InputArea, InputEvent, InputInjector};
use image::codecs::jpeg::JpegEncoder;
use serde::Deserialize;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, KeyButMask, Window};
use x11rb::rust_connection::RustConnection;
use xkbcommon::xkb::keysyms;

const MAX_WIDTH: u16 = 1280;
const MAX_HEIGHT: u16 = 960;
const MAX_BASELINE_BYTES: usize = MAX_WIDTH as usize * MAX_HEIGHT as usize * 3;

/// A single gesture or keystroke. Only a drag can span requests.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum PhoneInput {
    Tap { x: f64, y: f64 },
    Right { x: f64, y: f64 },
    Move { x: f64, y: f64 },
    Down { x: f64, y: f64 },
    Up { x: f64, y: f64 },
    Scroll { x: f64, y: f64, dy: i8 },
    Key { key: String },
    Release {},
}

/// Owned by the foreground sharing session. View-only sessions never open
/// an injector or need XTEST support.
pub struct PhoneDesktop {
    capture: X11Capture,
    control: Option<Control>,
    source: Option<(u16, u16)>,
    previous: Option<CapturedFrame>,
}

struct Control {
    injector: InputInjector,
    metadata: RustConnection,
    root: Window,
    area: CaptureArea,
}

impl PhoneDesktop {
    pub fn connect(
        display: Option<&str>,
        monitor: Option<&str>,
        allow_input: bool,
    ) -> RemoteResult<Self> {
        let area = monitor.map_or(CaptureArea::Root, |name| CaptureArea::Monitor(name.into()));
        let mut capture = X11Capture::connect(
            display,
            CaptureSource::Auto,
            MAX_WIDTH,
            area.clone(),
            ScalingPolicy::Auto,
        )?;
        capture.set_encoded_bounds(MAX_WIDTH, MAX_HEIGHT);
        let control = if allow_input {
            let (metadata, screen) = open_display(display)?;
            let root = metadata.setup().roots[screen].root;
            Some(Control {
                injector: InputInjector::connect(display)?,
                metadata,
                root,
                area,
            })
        } else {
            None
        };
        Ok(Self {
            capture,
            control,
            source: None,
            previous: None,
        })
    }

    /// Return a standalone JPEG, or no body when the previous image is
    /// still current. End the session on a capture error.
    pub fn frame(&mut self) -> RemoteResult<Option<Vec<u8>>> {
        let CaptureOutcome::Frame(frame) = self.capture.frame()? else {
            return Ok(None);
        };
        let size = (frame.source_width, frame.source_height);
        // The phone sends normalized points without a source epoch. Never
        // reinterpret in-flight gestures on a replacement desktop geometry.
        if self.source.is_some_and(|previous| previous != size) {
            self.release()?;
            return Err("desktop size changed, restart phone sharing".into());
        }
        let jpeg = encode_changed_frame(&mut self.previous, frame, &self.capture.image_recycler())?;
        self.source = Some(size);
        Ok(jpeg)
    }

    pub fn input(&mut self, input: PhoneInput) -> RemoteResult<()> {
        let control = self.control.as_mut().ok_or("phone sharing is view-only")?;
        if matches!(input, PhoneInput::Release {}) {
            return self.release();
        }
        let size = self
            .source
            .ok_or("wait for a desktop frame before sending input")?;
        let result = control.send(input, size, self.capture.input_area());
        if result.is_err() {
            // A rejected motion or a failed XTEST flush must not leave the
            // previous drag active. InputInjector also unwinds on drop.
            self.release()?;
        }
        result
    }

    /// Call when the browser disconnects, is suspended or its input lease expires.
    pub fn release(&mut self) -> RemoteResult<()> {
        if let Some(control) = &mut self.control
            && control.injector.has_pressed()
        {
            control.injector.release_all()?;
        }
        Ok(())
    }
}

// A forced XDamage refresh or a display without damage tracking can yield
// the same pixels again. Compare the final, cursor-composited RGB image
// before JPEG compression. The session still handles delivery and retries.
fn encode_changed_frame(
    previous: &mut Option<CapturedFrame>,
    frame: CapturedFrame,
    recycler: &CaptureImageRecycler,
) -> RemoteResult<Option<Vec<u8>>> {
    if previous
        .as_ref()
        .is_some_and(|old| old.geometry_epoch == frame.geometry_epoch && old.image == frame.image)
    {
        recycler.recycle_image(frame.image);
        return Ok(None);
    }
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(BoundedPayloadWriter::new(&mut jpeg, MAX_PAYLOAD_LEN), 75)
        .encode_image(&frame.image)?;
    // Move the new baseline into place, returning the previous allocation
    // to capture. A scaled image may still own a full-size staging buffer.
    // In that case forget the old baseline too, so A → B → A sends both changes.
    if let Some(old) = previous.take() {
        recycler.recycle_image(old.image);
    }
    if frame.image.as_raw().capacity() <= MAX_BASELINE_BYTES {
        *previous = Some(frame);
    } else {
        recycler.recycle_image(frame.image);
    }
    Ok(Some(jpeg))
}

impl Control {
    fn send(&mut self, input: PhoneInput, size: (u16, u16), area: InputArea) -> RemoteResult<()> {
        self.injector.take_keymap_change()?;
        let events = match input {
            PhoneInput::Key { key } => self.keystroke(&key)?,
            other => pointer_events(other, size)?,
        };
        // Recheck immediately before XTEST, even when no frame is due. A
        // monitor may have moved without changing the root's overall size.
        let geometry = self.metadata.get_geometry(self.root)?.reply()?;
        let current = resolve_capture_area(
            &self.metadata,
            self.root,
            &self.area,
            geometry.width,
            geometry.height,
        )?
        .unwrap_or(CaptureRegion {
            x: 0,
            y: 0,
            width: geometry.width,
            height: geometry.height,
        });
        if (current.x, current.y) != area.origin || (current.width, current.height) != size {
            return Err("shared display changed, restart phone sharing".into());
        }
        self.injector.inject_batch(&events, area)?;
        Ok(())
    }

    fn keystroke(&self, key: &str) -> RemoteResult<Vec<InputEvent>> {
        let shortcut = control_shortcut(key);
        let sym = shortcut
            .or_else(|| keysym(key))
            .ok_or("unsupported phone key")?;
        let setup = self.metadata.setup();
        let min = setup.min_keycode;
        let count = setup.max_keycode.saturating_sub(min).saturating_add(1);
        let mapping = self.metadata.get_keyboard_mapping(min, count)?.reply()?;
        let width = mapping.keysyms_per_keycode;
        let symbols = &mapping.keysyms;
        let events = if shortcut.is_some() {
            // Do not combine a shortcut with an existing local chord or
            // release Control while the desktop user is holding it.
            let modifiers = self.metadata.get_modifier_mapping()?.reply()?;
            let held = self.metadata.query_pointer(self.root)?.reply()?.mask;
            if held.intersects(
                KeyButMask::SHIFT
                    | KeyButMask::CONTROL
                    | KeyButMask::MOD1
                    | KeyButMask::MOD3
                    | KeyButMask::MOD4
                    | KeyButMask::MOD5,
            ) {
                return Err("host keyboard modifiers are active".into());
            }
            control_events(sym, min, width, symbols, &modifiers.keycodes)
        } else {
            key_events(sym, min, width, symbols)
        };
        events.ok_or_else(|| "key unavailable in the host keyboard map".into())
    }
}

fn pixel(value: f64, extent: u16) -> RemoteResult<u16> {
    if extent == 0 || !(0.0..=1.0).contains(&value) {
        return Err("invalid phone pointer coordinate".into());
    }
    Ok((value * f64::from(extent - 1)).round() as u16)
}

fn pointer_events(input: PhoneInput, (width, height): (u16, u16)) -> RemoteResult<Vec<InputEvent>> {
    use PhoneInput::*;
    let (x, y) = match input {
        Tap { x, y }
        | Right { x, y }
        | Down { x, y }
        | Up { x, y }
        | Move { x, y }
        | Scroll { x, y, .. } => (x, y),
        _ => return Err("expected a pointer gesture".into()),
    };
    let mut events = vec![InputEvent::Pointer {
        x: pixel(x, width)?,
        y: pixel(y, height)?,
    }];
    let click = |button| [true, false].map(|pressed| InputEvent::Button { button, pressed });
    match input {
        Tap { .. } => events.extend(click(1)),
        Right { .. } => events.extend(click(3)),
        Down { .. } => events.push(InputEvent::Button {
            button: 1,
            pressed: true,
        }),
        // Release only a press made by this injector, even after a remap.
        Up { .. } => events.push(InputEvent::ReleaseAll),
        Scroll { dy, .. } => {
            if !(1..=5).contains(&dy.unsigned_abs()) {
                return Err("invalid phone scroll distance".into());
            }
            for _ in 0..dy.unsigned_abs() {
                events.extend(click(if dy > 0 { 5 } else { 4 }));
            }
        }
        Move { .. } => {}
        _ => unreachable!(),
    }
    Ok(events)
}

fn keysym(key: &str) -> Option<u32> {
    use keysyms::*;
    Some(match key {
        "Enter" => KEY_Return,
        "Escape" => KEY_Escape,
        "Backspace" => KEY_BackSpace,
        "Tab" => KEY_Tab,
        "Delete" => KEY_Delete,
        "ArrowUp" => KEY_Up,
        "ArrowDown" => KEY_Down,
        "ArrowLeft" => KEY_Left,
        "ArrowRight" => KEY_Right,
        "Space" => KEY_space,
        "Home" => KEY_Home,
        "End" => KEY_End,
        "PageUp" => KEY_Page_Up,
        "PageDown" => KEY_Page_Down,
        _ => match key.as_bytes() {
            [byte @ b' '..=b'~'] => u32::from(*byte),
            _ => return None,
        },
    })
}

// Only these complete shortcuts are accepted. Control is never exposed as
// a separate key and the desktop keeps its own clipboard.
fn control_shortcut(key: &str) -> Option<u32> {
    Some(match key {
        "Ctrl+A" => keysyms::KEY_a,
        "Ctrl+C" => keysyms::KEY_c,
        "Ctrl+V" => keysyms::KEY_v,
        "Ctrl+Z" => keysyms::KEY_z,
        "Ctrl+F" => keysyms::KEY_f,
        _ => return None,
    })
}

fn chord(modifier: u8, code: u8) -> Vec<InputEvent> {
    let key = |keycode, pressed| InputEvent::Key { keycode, pressed };
    vec![
        key(modifier, true),
        key(code, true),
        key(code, false),
        key(modifier, false),
    ]
}

fn control_events(
    sym: u32,
    min: u8,
    width: u8,
    symbols: &[u32],
    modifiers: &[u8],
) -> Option<Vec<InputEvent>> {
    // Core modifier mapping has eight equal rows. Only accept a base-level
    // Control key assigned to the Control row and a non-modifier letter.
    let per = modifiers.len() / 8;
    if width == 0 || per == 0 || per * 8 != modifiers.len() {
        return None;
    }
    let mut control = None;
    let mut letter = None;
    for (index, row) in symbols.chunks_exact(usize::from(width)).enumerate() {
        let code = min.checked_add(u8::try_from(index).ok()?)?;
        if row[0] == sym && !modifiers.contains(&code) {
            letter.get_or_insert(code);
        } else if matches!(row[0], keysyms::KEY_Control_L | keysyms::KEY_Control_R)
            && modifiers[2 * per..3 * per].contains(&code)
            && !modifiers[..2 * per].contains(&code)
            && !modifiers[3 * per..].contains(&code)
        {
            control.get_or_insert(code);
        }
    }
    Some(chord(control?, letter?))
}

/// Only use the base and Shift levels of the first core group. Never replace
/// a host keymap entry to synthesize unsupported text.
fn key_events(sym: u32, min: u8, width: u8, symbols: &[u32]) -> Option<Vec<InputEvent>> {
    if width == 0 {
        return None;
    }
    let find = |symbol, level: usize| {
        let index = symbols
            .chunks_exact(usize::from(width))
            .position(|row| row.get(level) == Some(&symbol))?;
        min.checked_add(u8::try_from(index).ok()?)
    };
    let key = |keycode, pressed| InputEvent::Key { keycode, pressed };
    if let Some(code) = find(sym, 0) {
        return Some(vec![key(code, true), key(code, false)]);
    }
    let code = find(sym, 1)?;
    let shift = find(keysyms::KEY_Shift_L, 0).or_else(|| find(keysyms::KEY_Shift_R, 0))?;
    Some(chord(shift, code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use InputEvent::{Button, Key, Pointer, ReleaseAll};

    fn captured(image: image::RgbImage) -> CapturedFrame {
        CapturedFrame {
            geometry_epoch: 1,
            source_width: 1920,
            source_height: 1080,
            image,
        }
    }

    #[test]
    fn static_phone_readbacks_reuse_both_allocations_and_skip_jpeg() {
        let mut previous = None;
        let mut recycler = CaptureImageRecycler::default();
        let image = image::RgbImage::new(32, 16);
        let baseline = image.as_raw().as_ptr();
        let jpeg = encode_changed_frame(&mut previous, captured(image), &recycler)
            .unwrap()
            .unwrap();
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        assert_eq!(previous.as_ref().unwrap().image.as_raw().as_ptr(), baseline);
        let mut next = recycler.take(32, 16).unwrap();
        let spare = next.as_ptr();
        for _ in 0..100 {
            let frame = captured(image::RgbImage::from_raw(32, 16, next).unwrap());
            assert!(
                encode_changed_frame(&mut previous, frame, &recycler)
                    .unwrap()
                    .is_none()
            );
            next = recycler.take(32, 16).unwrap();
            assert_eq!(next.as_ptr(), spare);
        }
        // Even a one-channel change at the far edge must reach the encoder.
        *next.last_mut().unwrap() = 255;
        let frame = captured(image::RgbImage::from_raw(32, 16, next).unwrap());
        assert!(
            encode_changed_frame(&mut previous, frame, &recycler)
                .unwrap()
                .is_some()
        );
        let retired = recycler.take(32, 16).unwrap();
        assert_eq!(retired.as_ptr(), baseline);
        assert_eq!(previous.as_ref().unwrap().image.as_raw().as_ptr(), spare);
    }

    #[test]
    fn phone_baseline_cannot_hide_geometry_changes_or_outlive_a_skipped_allocation() {
        let mut previous = None;
        let recycler = CaptureImageRecycler::default();
        let mut encoded = |frame| {
            encode_changed_frame(&mut previous, frame, &recycler)
                .unwrap()
                .is_some()
        };
        assert!(encoded(captured(image::RgbImage::new(8, 4))));
        assert!(encoded(captured(image::RgbImage::new(4, 8))));
        let resized = |image| CapturedFrame {
            geometry_epoch: 2,
            ..captured(image)
        };
        assert!(encoded(resized(image::RgbImage::new(4, 8))));
        assert!(!encoded(resized(image::RgbImage::new(4, 8))));
        let mut bytes = Vec::with_capacity(MAX_BASELINE_BYTES + 1);
        bytes.resize(4 * 8 * 3, 255);
        assert!(encoded(resized(
            image::RgbImage::from_raw(4, 8, bytes).unwrap()
        )));
        assert!(previous.is_none());
        assert!(
            encode_changed_frame(
                &mut previous,
                resized(image::RgbImage::new(4, 8)),
                &recycler
            )
            .unwrap()
            .is_some()
        );
    }

    #[test]
    fn phone_requests_reject_extra_fields_and_untyped_input() {
        for json in [
            r#"{"type":"release","x":0}"#,
            r#"{"type":"tap","x":0.1,"y":0.7,"button":9}"#,
            r#"{"type":"move","x":0}"#,
            r#"{"type":"key","keycode":5}"#,
            r#"{"type":"scroll","x":0,"y":1,"dy":1.5}"#,
            r#"{"type":"unknown"}"#,
        ] {
            assert!(serde_json::from_str::<PhoneInput>(json).is_err(), "{json}");
        }
        assert!(matches!(
            serde_json::from_str::<PhoneInput>(r#"{"type":"release"}"#).unwrap(),
            PhoneInput::Release {}
        ));
    }

    #[test]
    fn coordinates_use_unscaled_source_pixels_and_preserve_edges() {
        for (extent, point, expected) in [
            (3840, 0., 0),
            (2160, 0.5, 1080),
            (3840, 1., 3839),
            (1, 1., 0),
        ] {
            assert_eq!(pixel(point, extent).unwrap(), expected);
        }
        for point in [-1., 1.01, f64::NAN, f64::INFINITY] {
            assert!(pixel(point, 100).is_err());
        }
        assert!(pixel(0.5, 0).is_err());
        let tap = serde_json::from_str(r#"{"type":"tap","x":0.5,"y":1}"#).unwrap();
        assert_eq!(
            pointer_events(tap, (1920, 1080)).unwrap(),
            [
                Pointer { x: 960, y: 1079 },
                Button {
                    button: 1,
                    pressed: true
                },
                Button {
                    button: 1,
                    pressed: false
                },
            ]
        );
    }

    #[test]
    fn gestures_end_with_release_and_scroll_is_bounded() {
        for (kind, edges) in [
            ("move", vec![]),
            (
                "down",
                vec![Button {
                    button: 1,
                    pressed: true,
                }],
            ),
            ("up", vec![ReleaseAll]),
            (
                "right",
                vec![
                    Button {
                        button: 3,
                        pressed: true,
                    },
                    Button {
                        button: 3,
                        pressed: false,
                    },
                ],
            ),
        ] {
            let input =
                serde_json::from_value(serde_json::json!({"type":kind,"x":0,"y":0})).unwrap();
            let events = pointer_events(input, (2, 2)).unwrap();
            assert_eq!(events[0], Pointer { x: 0, y: 0 });
            assert_eq!(&events[1..], edges);
        }
        let scroll = |dy| pointer_events(PhoneInput::Scroll { x: 1., y: 0., dy }, (8, 4));
        for (dy, button) in [(-5, 4), (2, 5)] {
            let batch = scroll(dy).unwrap();
            assert_eq!(batch.len(), 1 + usize::from(dy.unsigned_abs()) * 2);
            for pair in batch[1..].chunks_exact(2) {
                assert_eq!(
                    pair,
                    [
                        Button {
                            button,
                            pressed: true
                        },
                        Button {
                            button,
                            pressed: false
                        }
                    ]
                );
            }
        }
        for dy in [i8::MIN, -6, 0, 6, i8::MAX] {
            assert!(scroll(dy).is_err());
        }
    }

    #[test]
    fn phone_shortcuts_are_one_balanced_chord_or_nothing() {
        use keysyms::*;
        let key = |keycode, pressed| Key { keycode, pressed };
        let mods = [0, 0, 25, 0, 0, 0, 0, 0];
        let map = [
            KEY_a,
            KEY_A,
            KEY_Control_R,
            0,
            KEY_c,
            KEY_C,
            KEY_v,
            KEY_V,
            KEY_z,
            KEY_Z,
            KEY_f,
            KEY_F,
        ];
        for (name, code) in [
            ("Ctrl+A", 24),
            ("Ctrl+C", 26),
            ("Ctrl+V", 27),
            ("Ctrl+Z", 28),
            ("Ctrl+F", 29),
        ] {
            let sym = control_shortcut(name).unwrap();
            assert_eq!(
                control_events(sym, 24, 2, &map, &mods).unwrap(),
                [
                    key(25, true),
                    key(code, true),
                    key(code, false),
                    key(25, false)
                ]
            );
        }
        for invalid in [
            "Ctrl",
            "Control_L",
            "Ctrl+X",
            "Ctrl+c",
            "Ctrl+Shift+C",
            "Ctrl+C ",
            "Ctrl+V\n",
        ] {
            assert!(control_shortcut(invalid).is_none() && keysym(invalid).is_none());
        }
        for unavailable in [
            [0; 8],
            [0, 0, 25, 24, 0, 0, 0, 0],
            [0, 0, 25, 25, 0, 0, 0, 0],
        ] {
            assert!(control_events(KEY_a, 24, 2, &map, &unavailable).is_none());
        }
        assert!(control_events(KEY_A, 24, 2, &map, &mods).is_none());
        assert!(control_events(KEY_a, 24, 0, &map, &mods).is_none());
    }

    #[test]
    fn keys_are_named_or_printable_and_shift_is_balanced() {
        use keysyms::*;
        for key in ["Control_L", "Meta", "Escape ", "abc", "\n", "中", ""] {
            assert!(keysym(key).is_none(), "{key}");
        }
        for byte in b' '..=b'~' {
            assert_eq!(keysym(&char::from(byte).to_string()), Some(u32::from(byte)));
        }
        let map = [KEY_a, KEY_A, KEY_Shift_L, 0, KEY_Return, 0];
        let events = |name| key_events(keysym(name).unwrap(), 24, 2, &map);
        let key = |keycode, pressed| Key { keycode, pressed };
        assert_eq!(events("Enter").unwrap(), [key(26, true), key(26, false)]);
        assert_eq!(
            events("A").unwrap(),
            [key(25, true), key(24, true), key(24, false), key(25, false)]
        );
        assert!(events("z").is_none());
        assert!(key_events(KEY_A, 24, 2, &map[..2]).is_none());
        assert!(key_events(KEY_A, 24, 0, &map).is_none());
    }
}
