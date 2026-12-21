//! Committed phone IME text on X11. XTEST takes keycodes, not Unicode.
//! Use only empty, released non-modifier slots. Never replace a mapped key,
//! take clipboard ownership or send a paste shortcut to the focused window.

use super::{Control, InputArea, InputEvent, MAX_PHONE_TEXT_CHARS, RemoteResult, key_events};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, GetKeyboardMappingReply};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::GrabServer;

// Bound time spent handling one request even on a nearly full keyboard map.
const MAX_BATCHES: usize = 8;
const UNICODE_KEYSYM: u32 = 0x0100_0000;

#[derive(Default)]
struct Batch {
    bindings: Vec<(u8, u32)>,
    events: Vec<InputEvent>,
}

fn available(min: u8, map: &GetKeyboardMappingReply, modifiers: &[u8], held: &[u8; 32]) -> Vec<u8> {
    let width = usize::from(map.keysyms_per_keycode);
    if width == 0 {
        return Vec::new();
    }
    map.keysyms
        .chunks_exact(width)
        .enumerate()
        .rev()
        .filter_map(|(i, row)| {
            let code = min.checked_add(u8::try_from(i).ok()?)?;
            (row.iter().all(|&s| s == 0)
                && !modifiers.contains(&code)
                && held[usize::from(code / 8)] & (1 << (code % 8)) == 0)
                .then_some(code)
        })
        .collect()
}

// Resolve every character before altering a mapping or delivering a prefix.
// Only printable text is allowed, including Chinese punctuation. Line breaks
// and hidden direction overrides are not keyboard input.
fn plan(
    text: &str,
    min: u8,
    map: &GetKeyboardMappingReply,
    caps: bool,
    free: &[u8],
) -> Option<Vec<Batch>> {
    if !(1..=MAX_PHONE_TEXT_CHARS).contains(&text.chars().count()) {
        return None;
    }
    let mut batches = Vec::new();
    let mut batch = Batch::default();
    for ch in text.chars() {
        if ch.is_control()
            || matches!(ch, '\u{061c}' | '\u{200b}'..='\u{200f}' |
            '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fffd}')
        {
            return None;
        }
        if ch.is_ascii() {
            batch.events.extend(key_events(
                ch as u32,
                min,
                map.keysyms_per_keycode,
                &map.keysyms,
                caps,
            )?);
            continue;
        }
        let symbol = UNICODE_KEYSYM | ch as u32;
        let code = if let Some(&(code, _)) = batch.bindings.iter().find(|(_, sym)| *sym == symbol) {
            code
        } else {
            if batch.bindings.len() == free.len() {
                if batches.len() + 1 >= MAX_BATCHES {
                    return None;
                }
                batches.push(std::mem::take(&mut batch));
            }
            let code = *free.get(batch.bindings.len())?;
            batch.bindings.push((code, symbol));
            code
        };
        batch
            .events
            .extend([true, false].map(|pressed| InputEvent::Key {
                keycode: code,
                pressed,
            }));
    }
    batches.push(batch);
    Some(batches)
}

// Only hold the server for compare-and-change. Flush the ungrab even on
// failure, before touching the injector's separate connection or waiting.
fn with_grab(conn: &RustConnection, f: impl FnOnce() -> RemoteResult<()>) -> RemoteResult<()> {
    let grab = GrabServer::grab(conn)?;
    let result = f();
    drop(grab);
    conn.flush()?;
    result
}

fn spare_codes(control: &Control, min: u8, map: &GetKeyboardMappingReply) -> RemoteResult<Vec<u8>> {
    let conn = &control.metadata;
    let modifiers = conn.get_modifier_mapping()?.reply()?;
    let held = conn.query_keymap()?.reply()?;
    Ok(available(min, map, &modifiers.keycodes, &held.keys))
}

struct TemporaryKeys<'a> {
    conn: &'a RustConnection,
    installed: Vec<(u8, u32)>,
}

impl TemporaryKeys<'_> {
    fn restore(&mut self) -> RemoteResult<()> {
        if self.installed.is_empty() {
            return Ok(());
        }
        let conn = self.conn;
        with_grab(conn, || {
            for &(code, sym) in &self.installed {
                // Core XKB may mirror the two identical levels in group 2.
                // Leave any replacement binding made by a local tool alone.
                let current = conn.get_keyboard_mapping(code, 1)?.reply()?;
                let row = &current.keysyms;
                if row.starts_with(&[sym, sym])
                    && row
                        .iter()
                        .enumerate()
                        .skip(2)
                        .all(|(i, &s)| s == 0 || (i < 4 && s == sym))
                {
                    conn.change_keyboard_mapping(1, code, 2, &[0, 0])?.check()?;
                }
            }
            Ok(())
        })?;
        self.installed.clear();
        Ok(())
    }
}

impl Drop for TemporaryKeys<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

pub(super) fn send(
    control: &mut Control,
    text: &str,
    size: (u16, u16),
    area: InputArea,
    mut recheck: impl FnMut() -> bool,
) -> RemoteResult<()> {
    let conn = &control.metadata;
    let focus = conn.get_input_focus()?.reply()?.focus;
    let (min, map) = control.keyboard_mapping()?;
    let caps = control.check_modifiers()?;
    let free = spare_codes(control, min, &map)?;
    let batches = plan(text, min, &map, caps, &free).ok_or("unsupported phone text")?;
    for (index, batch) in batches.into_iter().enumerate() {
        if index > 0 && !recheck() {
            return Err("phone input interrupted".into());
        }
        control.check_area(size, area)?;
        let mut keys = TemporaryKeys {
            conn,
            installed: Vec::new(),
        };
        with_grab(conn, || {
            let (_, current) = control.keyboard_mapping()?;
            let free = spare_codes(control, min, &current)?;
            if current.keysyms != map.keysyms
                || current.keysyms_per_keycode != map.keysyms_per_keycode
                || batch.bindings.iter().any(|(code, _)| !free.contains(code))
                || control.check_modifiers()? != caps
                || conn.get_input_focus()?.reply()?.focus != focus
            {
                return Err("keyboard or input focus changed".into());
            }
            for &(code, sym) in &batch.bindings {
                conn.change_keyboard_mapping(1, code, 2, &[sym, sym])?
                    .check()?;
                keys.installed.push((code, sym));
            }
            Ok(())
        })?;
        control.injector.inject_batch(&batch.events, area)?;
        control.injector.sync()?;
        // MappingNotify consumers resolve the keysym in the receiving
        // process. Allow them to read it before restoring these empty slots.
        std::thread::sleep(Duration::from_millis(32));
        keys.restore()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> GetKeyboardMappingReply {
        GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms: vec![97, 65, 0, 0, 0, 0, 0, 0, 0, 22, 0, 0],
        }
    }

    #[test]
    fn only_empty_idle_non_modifier_keys_can_be_borrowed() {
        let mut held = [0; 32];
        held[1] = 1 << (11 - 8);
        assert_eq!(available(8, &map(), &[10], &held), [13, 9]);
    }

    #[test]
    fn mixed_text_reuses_only_identical_symbols_within_a_batch() {
        let parts = plan("中a文中𠮷！", 8, &map(), false, &[13, 9]).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].bindings, [(13, 0x1004e2d), (9, 0x1006587)]);
        assert_eq!(parts[1].bindings, [(13, 0x1020bb7), (9, 0x100ff01)]);
        let mut events = parts.iter().flat_map(|b| b.events.iter().copied());
        for keycode in [13, 8, 9, 13, 13, 9] {
            for pressed in [true, false] {
                assert_eq!(events.next(), Some(InputEvent::Key { keycode, pressed }));
            }
        }
        assert!(events.next().is_none());
    }

    #[test]
    fn reject_the_entire_run_on_invalid_text_or_insufficient_slots() {
        let check = |text: &str| plan(text, 8, &map(), false, &[9]).is_some();
        assert!(check(&"𠮷".repeat(128)));
        for bad in [
            "",
            "中文\n",
            "中\0",
            "文\u{202e}",
            "中\u{2029}",
            "a中!",
            "一二三四五六七八九",
            &"你".repeat(129),
        ] {
            assert!(!check(bad));
        }
        assert!(plan("a你", 8, &map(), false, &[]).is_none());
    }
}
