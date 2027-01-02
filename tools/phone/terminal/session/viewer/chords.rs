//! Decode complete xterm key events, never forward terminal escape bytes.
//! Unmodified navigation stays on the original Key path for older panes.
use super::{Event, Input};

fn chord(key: &str, bits: u8) -> Event {
    Event::Chord(Input::Chord {
        key: key.to_owned(),
        shift: bits & 1 != 0,
        alt: bits & 2 != 0,
        ctrl: bits & 4 != 0,
    })
}

pub(super) fn alt_letter(letter: u8) -> Event {
    let bits = 2 | u8::from(letter.is_ascii_uppercase());
    chord(&char::from(letter.to_ascii_lowercase()).to_string(), bits)
}

pub(super) fn sequence(ss3: bool, packet: &[u8]) -> Event {
    let Some((&end, params)) = packet.split_last() else {
        return Event::Invalid;
    };
    let (code, bits) = match params {
        [] if ss3 => (&[][..], 0),
        _ if ss3 => return Event::Invalid,
        [code @ .., b';', m @ b'2'..=b'8'] => (code, m - b'1'),
        _ => (params, 0),
    };
    let key = match (code, end) {
        (b"1", b'A') => "up",
        (b"1", b'B') => "down",
        (b"1", b'C') => "right",
        (b"1", b'D') => "left",
        (b"1", b'H' | b'~') => "home",
        (b"1", b'F') | (b"4", b'~') => "end",
        (b"2", b'~') => "insert",
        (b"3", b'~') => "delete",
        (b"5", b'~') => "page_up",
        (b"6", b'~') => "page_down",
        (b"11", b'~') => "f1",
        (b"12", b'~') => "f2",
        (b"13", b'~') => "f3",
        (b"14", b'~') => "f4",
        (b"15", b'~') => "f5",
        (b"17", b'~') => "f6",
        (b"18", b'~') => "f7",
        (b"19", b'~') => "f8",
        (b"20", b'~') => "f9",
        (b"21", b'~') => "f10",
        (b"23", b'~') => "f11",
        (b"24", b'~') => "f12",
        (_, b'P'..=b'S') if ss3 || (code == b"1" && bits != 0) => {
            ["f1", "f2", "f3", "f4"][usize::from(end - b'P')]
        }
        _ => return Event::Invalid,
    };
    chord(key, bits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phone::terminal::session::viewer::{Keyboard, Mode, Role, View, tests::state};

    #[test]
    fn fragmented_navigation_decodes_all_modifier_combinations() {
        for bits in 1..=7 {
            let bytes = format!("\x1b[1;{}D", bits + 1);
            let mut keyboard = Keyboard::default();
            for byte in bytes.bytes().take(bytes.len() - 1) {
                keyboard.bytes.push(byte);
                assert!(keyboard.next().is_none());
            }
            keyboard.bytes.extend_from_slice(b"D\r");
            assert!(
                matches!(keyboard.next(), Some(Event::Chord(Input::Chord { key, shift, alt, ctrl }))
                if key == "left" && shift == (bits & 1 != 0) && alt == (bits & 2 != 0) && ctrl == (bits & 4 != 0))
            );
            assert_eq!(keyboard.bytes, b"\r");
        }
    }

    #[test]
    fn only_known_chords_reach_the_live_view_or_armed_key_mode() {
        for (bytes, expected) in [
            ("\x1bOP", "f1"),
            ("\x1b[1;5S", "f4"),
            ("\x1b[24;2~", "f12"),
            ("\x1b[2~", "insert"),
            ("\x1bb", "b"),
            ("\x1b[5;3~", "page_up"),
        ] {
            let event = || {
                Keyboard {
                    bytes: bytes.into(),
                    ..Keyboard::default()
                }
                .next()
                .unwrap()
            };
            let edit = state(Role::Edit);
            let mut view = View::default();
            assert!(view.direct(&state(Role::Propose), event()).is_none());
            assert!(
                matches!(view.direct(&edit, event()), Some(super::super::Request::Write {
                input: Input::Chord { key, .. }, ..
            }) if key == expected)
            );
            assert!(view.event(&edit, event(), 3).is_none());
            view.mode = Mode::Key;
            assert!(view.event(&edit, event(), 3).is_some());
        }
        for bytes in [
            "\x1b[1;9D",
            "\x1b[1;12D",
            "\x1b[200;2~",
            "\x1b[3;4;5~",
            "\x1b[<0;1;2M",
            "\x1b[1;5u",
        ] {
            let mut keyboard = Keyboard {
                bytes: bytes.into(),
                ..Keyboard::default()
            };
            assert!(matches!(keyboard.next(), Some(Event::Invalid)));
            assert!(keyboard.bytes.is_empty());
        }
    }
}
