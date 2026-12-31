//! Resolve text outside the base X11 binding layout.
//!
//! XKB-aware core events keep the layout group separate from level
//! selectors such as AltGr. Read the key types and symbols at the same
//! instant on a map change, never on a keystroke.

use smallvec::SmallVec;
use x11rb::protocol::xproto::ModMask;

// Caps Lock and command modifiers do not take part in search text.
// Layouts can attach a level selector to any remaining real modifier.
fn selectors() -> u8 {
    (ModMask::M2 | ModMask::M3 | ModMask::M5).bits() as u8
}

#[derive(Default)]
pub(crate) struct TextLayouts {
    pub(crate) keyboard: Option<u8>,
    keys: Vec<Key>,
    symbols: Vec<u32>,
    types: Vec<KeyType>,
}

#[derive(Default, Clone, Copy)]
struct Key {
    start: u16,
    groups: u8,
    width: u8,
    types: [u8; 4],
}

impl Key {
    /// XKB groupInfo: wrap by default, clamp, or redirect out-of-range groups.
    fn group(self, state: u16) -> usize {
        let group = usize::from((state >> 13) & 3);
        let count = usize::from(self.groups & 0x0f);
        if count <= 1 {
            return 0;
        }
        if group < count {
            return group;
        }
        match self.groups & 0xc0 {
            0x40 => count - 1,
            0x80 => usize::from((self.groups >> 4) & 3),
            _ => group % count,
        }
    }
}

struct KeyType {
    mask: u8,
    // Exact modifier combination, selected level, preserved modifiers.
    levels: SmallVec<[(u8, u8, u8); 4]>,
}

impl KeyType {
    fn new(mask: u8, entries: impl Iterator<Item = (bool, u8, u8, u8)>) -> Self {
        let text_mask = selectors() | ModMask::SHIFT.bits() as u8;
        Self {
            mask: mask & text_mask,
            levels: entries
                .filter(|&(active, mods, _, _)| active && mods & !text_mask == 0)
                .map(|(_, mods, level, preserve)| (mods, level, preserve))
                .collect(),
        }
    }

    fn resolve(&self, state: u16) -> (usize, u8) {
        let active = state as u8 & self.mask;
        match self.levels.iter().find(|&&(mask, _, _)| mask == active) {
            Some(&(_, level, preserve)) => (usize::from(level), active & !preserve),
            None => (0, active),
        }
    }
}

impl TextLayouts {
    pub(crate) fn refresh(&mut self, read: impl FnOnce() -> Option<Self>) {
        if self.keyboard.is_some() {
            *self = read().unwrap_or_else(|| Self {
                keyboard: self.keyboard,
                ..Default::default()
            });
        }
    }

    fn add(&mut self, code: u8, groups: u8, width: u8, types: [u8; 4], symbols: &[u32]) {
        let count = usize::from(groups & 0x0f);
        let size = count * usize::from(width);
        if !(1..=4).contains(&count) || width == 0 || symbols.len() < size {
            return;
        }
        if count == 1
            && self
                .types
                .get(usize::from(types[0]))
                .is_none_or(|ty| ty.mask & selectors() == 0)
        {
            return;
        }
        let Ok(start) = u16::try_from(self.symbols.len()) else {
            return;
        };
        if self.keys.is_empty() {
            self.keys.resize(256, Key::default());
        }
        self.keys[usize::from(code)] = Key {
            start,
            groups,
            width,
            types,
        };
        self.symbols.extend_from_slice(&symbols[..size]);
    }

    pub(crate) fn symbol(&self, code: u8, state: u16) -> Option<u32> {
        if state & (0x6000 | u16::from(selectors())) == 0 {
            return None;
        }
        let key = self.keys.get(usize::from(code))?;
        let width = usize::from(key.width);
        if width == 0 {
            return None;
        }
        let group = key.group(state);
        if group >= usize::from(key.groups & 0x0f) {
            return None;
        }
        let ty = self.types.get(usize::from(key.types[group]))?;
        let (level, consumed) = ty.resolve(state);
        if (group == 0 && consumed & selectors() == 0) || level >= width {
            return None;
        }
        self.symbols
            .get(usize::from(key.start) + group * width + level)
            .copied()
    }
}

#[cfg(any(feature = "backend-x11rb", feature = "backend-xcb"))]
pub(crate) mod x11rb_text {
    use super::{KeyType, TextLayouts};
    use x11rb::connection::RequestConnection;
    use x11rb::protocol::xkb::{self, ConnectionExt as _};

    pub(crate) fn subscribe(conn: &impl RequestConnection) -> Option<TextLayouts> {
        if !conn.xkb_use_extension(1, 0).ok()?.reply().ok()?.supported {
            return None;
        }
        let events = xkb::EventType::MAP_NOTIFY | xkb::EventType::NEW_KEYBOARD_NOTIFY;
        let parts = xkb::MapPart::KEY_SYMS
            | xkb::MapPart::KEY_TYPES
            | xkb::MapPart::MODIFIER_MAP
            | xkb::MapPart::VIRTUAL_MODS
            | xkb::MapPart::VIRTUAL_MOD_MAP;
        let select = conn
            .xkb_select_events(
                xkb::ID::USE_CORE_KBD.into(),
                Default::default(),
                events,
                parts,
                parts,
                &Default::default(),
            )
            .ok()?;
        let layouts = read(conn);
        select.check().ok()?;
        layouts
    }

    pub(crate) fn read(conn: &impl RequestConnection) -> Option<TextLayouts> {
        let reply = conn
            .send_trait_request_with_reply(xkb::GetMapRequest {
                device_spec: xkb::ID::USE_CORE_KBD.into(),
                full: xkb::MapPart::KEY_SYMS | xkb::MapPart::KEY_TYPES,
                ..Default::default()
            })
            .ok()?
            .reply()
            .ok()?;
        let types = reply
            .map
            .types_rtrn?
            .iter()
            .map(|ty| {
                KeyType::new(
                    ty.mods_mask.bits() as u8,
                    ty.map.iter().enumerate().map(|(index, e)| {
                        let preserve = ty.preserve.get(index).map_or(0, |p| p.mask.bits() as u8);
                        (e.active, e.mods_mask.bits() as u8, e.level, preserve)
                    }),
                )
            })
            .collect();
        let mut layouts = TextLayouts {
            keyboard: Some(reply.device_id),
            types,
            ..Default::default()
        };
        for (code, row) in (reply.first_key_sym..=u8::MAX).zip(reply.map.syms_rtrn?) {
            layouts.add(code, row.group_info, row.width, row.kt_index, &row.syms);
        }
        Some(layouts)
    }
}

#[cfg(feature = "backend-xcb")]
pub(crate) mod xcb_text {
    use super::{TextLayouts, x11rb_text};
    use x11rb::xcb_ffi::XCBConnection;

    // Borrow the existing XCB connection for checked XKB requests only.
    // XCB still owns the event queue and its extension dispatch.
    pub(crate) fn subscribe(conn: &xcb::Connection) -> Option<TextLayouts> {
        if !conn
            .active_extensions()
            .any(|ext| ext == xcb::Extension::Xkb)
        {
            return None;
        }
        x11rb_text::subscribe(&XCBConnection::from_existing_connection(conn).ok()?)
    }

    pub(crate) fn read(conn: &xcb::Connection) -> Option<TextLayouts> {
        x11rb_text::read(&XCBConnection::from_existing_connection(conn).ok()?)
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyType, TextLayouts};

    #[cfg(all(feature = "backend-x11rb", feature = "backend-xcb"))]
    #[test]
    fn x11_clients_receive_the_same_live_layout_remap() {
        use super::{x11rb_text, xcb_text};
        use x11rb::connection::Connection as _;
        use x11rb::protocol::Event;
        use x11rb::protocol::xproto::ConnectionExt as _;

        let server = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let display = Some(server.name());
        let (rb, _) = x11rb::connect(display).unwrap();
        let (xc, _) =
            xcb::Connection::connect_with_extensions(display, &[], &[xcb::Extension::Xkb]).unwrap();
        let mut a = x11rb_text::subscribe(&rb).unwrap();
        let mut b = xcb_text::subscribe(&xc).unwrap();
        assert_eq!(a.keyboard, b.keyboard);
        for (plain, shifted) in [('y', 'Y'), ('v', 'V')] {
            let extra = [u32::from(plain), u32::from(shifted)];
            let symbols = [u32::from('z'), u32::from('Z'), extra[0], extra[1]];
            rb.change_keyboard_mapping(1, 52, 4, &symbols)
                .unwrap()
                .check()
                .unwrap();
            a.refresh(|| x11rb_text::read(&rb));
            b.refresh(|| xcb_text::read(&xc));
            for (state, symbol) in [(0x2000, extra[0]), (0x2001, extra[1])] {
                assert_eq!(a.symbol(52, state), Some(symbol));
                assert_eq!(b.symbol(52, state), Some(symbol));
            }
            let mut rb_events = 0;
            while let Some(event) = rb.poll_for_event().unwrap() {
                if matches!(event, Event::XkbMapNotify(e) if Some(e.device_id) == a.keyboard) {
                    rb_events += 1;
                }
            }
            let mut xc_events = 0;
            while let Some(event) = xc.poll_for_event().unwrap() {
                if matches!(event, xcb::Event::Xkb(xcb::xkb::Event::MapNotify(e)) if Some(e.device_id()) == b.keyboard)
                {
                    xc_events += 1;
                }
            }
            assert_eq!((rb_events, xc_events), (1, 1));
        }
    }

    fn basic_map() -> TextLayouts {
        TextLayouts {
            types: vec![KeyType::new(1, [(true, 1, 1, 0)].into_iter())],
            ..Default::default()
        }
    }

    #[test]
    fn layout_levels_use_real_selectors_and_respect_preserved_modifiers() {
        let mut map = basic_map();
        for (index, mask) in [0x20, 0x80].into_iter().enumerate() {
            let entries = [(true, 1, 1, 0), (true, mask, 2, 0), (true, mask | 1, 3, 0)];
            map.types.push(KeyType::new(mask | 1, entries.into_iter()));
            let code = index as u8 + 24;
            map.add(code, 1, 4, [index as u8 + 1; 4], &[113, 81, 64, 937]);
            // Num Lock and buttons do not override a consumed level selector.
            assert_eq!(map.symbol(code, u16::from(mask) | 0x1110), Some(64));
            assert_eq!(map.symbol(code, u16::from(mask) | 1), Some(937));
            assert_eq!(map.symbol(code, u16::from(mask) ^ 0xa0), None);
        }
        let entries = [(false, 0x20, 2, 0), (true, 0x20, 1, 0x20)];
        map.types.push(KeyType::new(0x20, entries.into_iter()));
        map.add(32, 1, 3, [3; 4], &[113, 81, 64]);
        assert_eq!(map.symbol(32, 0x20), None);
    }

    #[test]
    fn groups_are_independent_of_modifiers_buttons_and_extra_levels() {
        let mut map = basic_map();
        assert_eq!(map.symbol(52, 1 << 13), None);
        map.add(52, 1, 4, [0; 4], &[1, 2, 3, 4]);
        assert!(map.keys.is_empty());
        map.add(
            52,
            4,
            3,
            [0; 4],
            &[1, 2, 3, 11, 12, 13, 21, 22, 23, 31, 32, 33],
        );
        assert_eq!(map.symbol(52, 0x80), None);
        assert_eq!(map.symbol(52, 0x1fff), None);
        assert_eq!(map.symbol(52, 0x2001), Some(12));
        assert_eq!(map.symbol(52, 0x4180), Some(21));
        assert_eq!(map.symbol(52, 0x6000), Some(31));
        assert_eq!(map.symbol(51, 0x6000), None);
    }

    #[test]
    fn keys_with_fewer_groups_follow_xkb_wrap_clamp_and_redirect() {
        let mut map = basic_map();
        for (key, info) in [(1, 2), (2, 0x42), (3, 0x83), (4, 0x93)] {
            map.add(key, info, 1, [0; 4], &[1, 2, 3]);
        }
        assert_eq!(map.symbol(1, 0x4000), None);
        assert_eq!(map.symbol(1, 0x6000), Some(2));
        assert_eq!(map.symbol(2, 0x4000), Some(2));
        assert_eq!(map.symbol(3, 0x6000), None);
        assert_eq!(map.symbol(4, 0x6000), Some(2));
    }

    #[test]
    fn refresh_skips_unavailable_xkb_and_never_reuses_old_text_on_error() {
        let mut map = basic_map();
        map.refresh(|| panic!("a legacy server must not receive XKB requests"));
        map.keyboard = Some(3);
        map.add(52, 2, 1, [0; 4], &[1, 2]);
        assert_eq!(map.symbol(52, 0x2000), Some(2));
        map.refresh(|| None);
        assert_eq!(map.symbol(52, 0x2000), None);
        assert_eq!(map.keyboard, Some(3));
        map.refresh(|| {
            let mut fresh = TextLayouts {
                keyboard: Some(3),
                ..basic_map()
            };
            fresh.add(52, 2, 1, [0; 4], &[1, 9]);
            Some(fresh)
        });
        assert_eq!(map.symbol(52, 0x2000), Some(9));
    }

    #[test]
    fn incomplete_or_empty_rows_leave_the_base_lookup_in_charge() {
        let mut map = basic_map();
        for (key, info, width) in [(1, 2, 3), (2, 0, 1), (3, 5, 1), (4, 2, 0)] {
            map.add(key, info, width, [0; 4], &[1, 2, 3, 4]);
        }
        assert!(map.keys.is_empty());
        map.add(255, 2, 2, [0; 4], &[1, 2, 0, 0]);
        // A mapped NoSymbol must not synthesize the base character.
        assert_eq!(map.symbol(255, 0x2000), Some(0));
    }
}
