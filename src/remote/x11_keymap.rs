//! Per-keycode description of the core X11 keyboard and modifier maps.
//!
//! The LAN MVP forwards core keycodes so the host X server can perform its
//! normal XKB processing and autorepeat. A raw keycode is only meaningful when
//! both peers turn it into the same keysym, so input negotiation compares the
//! two maps and fails closed to pointer-only on a mismatch.
//!
//! Comparing whole maps by hash made that brittle on real machines. Tools that
//! type text through XTEST bind spare keycodes to the characters they need and
//! do not always put them back, and the core table can widen as a side
//! effect. Two desktops with the same layout then disagreed, and keyboard
//! control silently dropped to pointer-only.
//!
//! Only keys bound on both sides at negotiation can be injected. New bindings
//! on spare keys do not enlarge this set. Losing a shared key or changing its
//! meaning ends the session. Physical modifier assignments must agree, too.
//! Known XKB PC conventions differ in their synthetic modifier assignments.

use super::RemoteResult;
use sha2::{Digest, Sha256};
use std::fmt;
use std::io;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt as _;
use xkbcommon::xkb::keysyms::{
    KEY_Alt_L, KEY_F35, KEY_Hyper_L, KEY_ISO_Level5_Shift, KEY_Mode_switch,
};

const KEY_DOMAIN: &[u8] = b"jwm-remote/v2/x11-core-key";
const MODIFIER_DOMAIN: &[u8] = b"jwm-remote/v2/x11-modifiers";
const NO_SYMBOL: u32 = 0;
const MIN_X11_KEYCODE: u8 = 8;
/// Bytes of each keycode's digest. A collision only matters between two
/// keycodes that already disagree, and 2^-24 per key is far below the rate
/// at which a person notices a wrong character.
pub const KEY_DIGEST_LEN: usize = 3;
const MODIFIER_DIGEST_LEN: usize = 32;
/// Largest encoded table: minimum keycode, count, modifiers, 248 keycodes.
pub const MAX_ENCODED_KEYMAP_LEN: usize =
    2 + MODIFIER_DIGEST_LEN + (256 - MIN_X11_KEYCODE as usize) * KEY_DIGEST_LEN;
/// Fewer shared keycodes than this cannot be a real keyboard, so agreement on
/// them proves nothing.
const MIN_SHARED_KEYCODES: usize = 32;
/// Differing keycodes named in a diagnostic before the rest are counted.
const SHOWN_DIFFERING_KEYCODES: usize = 8;
const UNBOUND: [u8; KEY_DIGEST_LEN] = [0; KEY_DIGEST_LEN];

// XKB's pc symbols use synthetic keys for virtual-to-real modifier mapping.
// In xkeyboard-config 2.35, <MDSW> is in Mod5 and <ALT> is unassigned.
// In 2.41, <LVL5> is in Mod3 and <ALT> in Mod1. In 2.46, <HYPR> is
// still defined but no longer belongs to Mod4 by default. Match the
// complete modifier map and check every physical key separately.
const PC_VIRTUAL_KEYS: [u8; 2] = [203, 204];
const MODE_SWITCH_MAP: [[u8; 4]; 8] = [
    [50, 62, 0, 0],
    [66, 0, 0, 0],
    [37, 105, 0, 0],
    [64, 108, 205, 0],
    [77, 0, 0, 0],
    [0; 4],
    [133, 134, 206, 207],
    [92, 203, 0, 0],
];
const LEVEL_FIVE_MAP: [[u8; 4]; 8] = [
    [50, 62, 0, 0],
    [66, 0, 0, 0],
    [37, 105, 0, 0],
    [64, 108, 204, 205],
    [77, 0, 0, 0],
    [203, 0, 0, 0],
    [133, 134, 206, 207],
    [92, 0, 0, 0],
];

const SEPARATE_HYPER_MAP: [[u8; 4]; 8] = {
    let mut map = LEVEL_FIVE_MAP;
    map[6] = [133, 134, 206, 0];
    map
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum PcMap {
    ModeSwitch,
    LevelFive,
    SeparateHyper,
}

impl PcMap {
    // Only the original pair has a cached alternate wire convention.
    fn alternate(self) -> Option<[u8; MODIFIER_DIGEST_LEN]> {
        let other = match self {
            Self::ModeSwitch => LEVEL_FIVE_MAP,
            Self::LevelFive => MODE_SWITCH_MAP,
            Self::SeparateHyper => return None,
        };
        Some(modifier_digest(4, other.as_flattened()))
    }
}

/// One side's keymap, as compared during negotiation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeymapTable {
    min_keycode: u8,
    /// Digest of each keycode's base symbols from `min_keycode` up;
    /// [`UNBOUND`] for a keycode with none.
    keys: Vec<[u8; KEY_DIGEST_LEN]>,
    modifiers: [u8; MODIFIER_DIGEST_LEN],
}

/// The outcome of comparing two keymaps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeymapMatch {
    Compatible,
    /// Shift, Control, Lock or a ModN modifier sits on different keycodes.
    ModifiersDiffer,
    /// Keycodes bound on both sides to different symbols.
    KeysDiffer(Vec<u8>),
    /// Too few keycodes are bound on both sides to compare meaningfully.
    TooFewShared(usize),
}

impl fmt::Display for KeymapMatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Compatible => f.write_str("keymaps agree"),
            Self::ModifiersDiffer => f.write_str("modifier keys differ"),
            Self::KeysDiffer(keycodes) => {
                let shown = keycodes
                    .iter()
                    .take(SHOWN_DIFFERING_KEYCODES)
                    .map(u8::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "{} keys differ (keycodes {shown}", keycodes.len())?;
                if keycodes.len() > SHOWN_DIFFERING_KEYCODES {
                    f.write_str(", ...")?;
                }
                f.write_str(")")
            }
            Self::TooFewShared(shared) => {
                write!(f, "only {shared} keys are bound on both sides")
            }
        }
    }
}

/// Canonical local levels for translating named phone actions. Only the
/// compact comparison table is ever sent to a desktop peer.
#[cfg(feature = "remote-wayland")]
pub(super) struct NativeKeymap {
    pub table: KeymapTable,
    pub symbols: Vec<u32>,
    /// Local XKB policy only. Repeat never changes the negotiated table.
    pub repeatable: [bool; 256],
    pub modifiers: Vec<u8>,
}

impl KeymapTable {
    /// The table a view-only viewer sends: no keyboard to describe.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            min_keycode: 0,
            keys: Vec::new(),
            modifiers: [0; MODIFIER_DIGEST_LEN],
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Read the current core keyboard and modifier maps from `conn`.
    pub fn read<C: Connection>(conn: &C) -> RemoteResult<Self> {
        let setup = conn.setup();
        let count = setup
            .max_keycode
            .checked_sub(setup.min_keycode)
            .and_then(|range| range.checked_add(1))
            .ok_or_else(|| invalid_data("X11 keyboard keycode range is invalid"))?;
        let keyboard = conn
            .get_keyboard_mapping(setup.min_keycode, count)?
            .reply()?;
        let modifiers = conn.get_modifier_mapping()?.reply()?;
        Ok(Self::from_core(
            setup.min_keycode,
            count,
            keyboard.keysyms_per_keycode,
            &keyboard.keysyms,
            modifiers.keycodes_per_modifier(),
            &modifiers.keycodes,
        ))
    }

    /// Describe the compositor's *actual* XKB map in the same two groups and
    /// two levels the desktop wire protocol compares for a core X11 keyboard.
    /// This is never used in place of the full proof for a scoped lease.
    #[cfg(feature = "remote-wayland")]
    pub(super) fn native(bytes: &[u8]) -> RemoteResult<NativeKeymap> {
        use xkbcommon::xkb;
        let text = std::str::from_utf8(bytes.strip_suffix(&[0]).unwrap_or(bytes))?;
        if text.is_empty() || text.len() > super::wayland_io::MAX_KEYMAP || text.contains('\0') {
            return Err(invalid_data("invalid desktop keyboard map").into());
        }
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let map = xkb::Keymap::new_from_string(
            &ctx,
            text.into(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| invalid_data("cannot compile desktop keyboard map"))?;
        // xkbcommon exposes the real modifier bindings in its own canonical
        // serialization. Never parse the peer's original text for this.
        let names = [
            "Shift", "Lock", "Control", "Mod1", "Mod2", "Mod3", "Mod4", "Mod5",
        ];
        let mut rows: [Vec<u8>; 8] = Default::default();
        let malformed = || invalid_data("unrepresentable desktop modifier mapping");
        let canonical = map.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        for line in canonical.lines().map(str::trim) {
            let Some(line) = line.strip_prefix("modifier_map ") else {
                continue;
            };
            let (modifier, values) = line.split_once('{').ok_or_else(malformed)?;
            let index = names
                .iter()
                .position(|&name| name == modifier.trim())
                .ok_or_else(malformed)?;
            for key in values.strip_suffix("};").ok_or_else(malformed)?.split(',') {
                let name = key
                    .trim()
                    .strip_prefix('<')
                    .and_then(|v| v.strip_suffix('>'))
                    .ok_or_else(malformed)?;
                let code = map.key_by_name(name).ok_or_else(malformed)?;
                rows[index].push(u8::try_from(u32::from(code))?);
            }
        }
        let width = rows.iter().map(Vec::len).max().unwrap_or_default();
        if width == 0 || width > u8::MAX.into() {
            return Err(malformed().into());
        }
        let mut modifiers = Vec::with_capacity(8 * width);
        for row in &mut rows {
            row.resize(width, 0);
            modifiers.extend_from_slice(row);
        }
        let mut symbols = Vec::with_capacity(248 * 4);
        let mut repeatable = [false; 256];
        for code in MIN_X11_KEYCODE..=u8::MAX {
            let key = xkb::Keycode::new(code.into());
            repeatable[usize::from(code)] = map.key_repeats(key);
            let mut row = [0; 4];
            let mut supported = true;
            for group in 0..map.num_layouts_for_key(key).min(2) {
                for level in 0..map.num_levels_for_key(key, group).min(2) {
                    match map.key_get_syms_by_level(key, group, level) {
                        [] => {}
                        [sym] => row[(2 * group + level) as usize] = sym.raw(),
                        _ => supported = false,
                    }
                }
            }
            symbols.extend(if supported { row } else { [0; 4] });
        }
        let table = Self::from_core(MIN_X11_KEYCODE, 248, 4, &symbols, width as u8, &modifiers);
        Ok(NativeKeymap {
            table,
            symbols,
            repeatable,
            modifiers,
        })
    }

    /// Build a table from the raw core-protocol replies.
    fn from_core(
        min_keycode: u8,
        count: u8,
        keysyms_per_keycode: u8,
        keysyms: &[u32],
        keycodes_per_modifier: u8,
        modifier_keycodes: &[u8],
    ) -> Self {
        let width = usize::from(keysyms_per_keycode);
        let keys = (min_keycode..=u8::MAX)
            .take(usize::from(count))
            .enumerate()
            .map(|(index, code)| {
                let row = keysyms
                    .get(index * width..(index + 1) * width)
                    .unwrap_or_default();
                // Text injection can leave different characters in the same
                // spare slot on both desktops. Exclude the marked row before
                // hashing so it is neither offered nor forwarded, even to
                // older hosts. Keep all modifier checks strict.
                if matches!(
                    row,
                    [0x0100_0100..=0x0110_ffff, KEY_F35, 0x0100_eeee, KEY_F35, ..]
                ) && !modifier_keycodes.contains(&code)
                    && !PC_VIRTUAL_KEYS.contains(&code)
                {
                    return UNBOUND;
                }
                key_digest(row)
            })
            .collect();
        Self {
            min_keycode,
            keys,
            modifiers: modifier_digest(keycodes_per_modifier, modifier_keycodes),
        }
    }

    /// Append the wire form: minimum keycode, count, modifiers, then digests.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.push(self.min_keycode);
        // A table holds at most 248 keycodes, so its count fits a byte.
        out.push(u8::try_from(self.keys.len()).unwrap_or(u8::MAX));
        out.extend_from_slice(&self.modifiers);
        for key in &self.keys {
            out.extend_from_slice(key);
        }
    }

    pub fn decode(bytes: &[u8]) -> RemoteResult<Self> {
        let [min_keycode, count, rest @ ..] = bytes else {
            return Err(invalid_data("keymap description is truncated").into());
        };
        let count = usize::from(*count);
        if rest.len() != MODIFIER_DIGEST_LEN + count * KEY_DIGEST_LEN {
            return Err(invalid_data("keymap description has an invalid length").into());
        }
        if count == 0 {
            if *min_keycode != 0 || rest.iter().any(|&byte| byte != 0) {
                return Err(invalid_data("an empty keymap description must be all zero").into());
            }
            return Ok(Self::empty());
        }
        if *min_keycode < MIN_X11_KEYCODE || usize::from(*min_keycode) + count > 256 {
            return Err(invalid_data("keymap description has an invalid keycode range").into());
        }
        let (modifiers, keys) = rest.split_at(MODIFIER_DIGEST_LEN);
        Ok(Self {
            min_keycode: *min_keycode,
            keys: keys
                .chunks_exact(KEY_DIGEST_LEN)
                .map(|key| key.try_into().unwrap())
                .collect(),
            modifiers: modifiers.try_into().unwrap(),
        })
    }

    fn virtual_hyper(&self) -> bool {
        self.key(207) == Some(key_digest(&[NO_SYMBOL, KEY_Hyper_L]))
    }

    fn pc_map(&self) -> Option<PcMap> {
        if self.key(204) != Some(key_digest(&[NO_SYMBOL, KEY_Alt_L])) {
            return None;
        }
        let matches = |map: &[[u8; 4]; 8]| self.modifiers == modifier_digest(4, map.as_flattened());
        let key = self.key(203)?;
        if key == key_digest(&[KEY_Mode_switch]) && matches(&MODE_SWITCH_MAP) {
            Some(PcMap::ModeSwitch)
        } else if key == key_digest(&[KEY_ISO_Level5_Shift]) {
            if matches(&LEVEL_FIVE_MAP) {
                Some(PcMap::LevelFive)
            } else if matches(&SEPARATE_HYPER_MAP) && self.virtual_hyper() {
                Some(PcMap::SeparateHyper)
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Older hosts require an exact modifier digest. Offer the same physical
    /// keys in their convention, excluding the two virtual slots entirely.
    /// Keep the original table for local MappingNotify checks.
    pub(super) fn alternate_pc_offer(&self) -> Option<Self> {
        let modifiers = self.pc_map()?.alternate()?;
        let mut offer = self.clone();
        offer.modifiers = modifiers;
        for code in PC_VIRTUAL_KEYS {
            offer.keys[usize::from(code - self.min_keycode)] = UNBOUND;
        }
        if self.virtual_hyper() {
            offer.keys[usize::from(207 - self.min_keycode)] = UNBOUND;
        }
        Some(offer)
    }

    pub(super) fn forwards_key(&self, code: u8) -> bool {
        self.key(code).is_some()
            && !((PC_VIRTUAL_KEYS.contains(&code) || (code == 207 && self.virtual_hyper()))
                && self.pc_map().is_some())
    }

    // A cached offer for an older host has no virtual symbols. After a host
    // upgrade, recognize it against the other complete stock PC map as well.
    // A truncated table or one missing just one slot is not such an offer.
    fn omits_pc_virtuals(&self) -> bool {
        PC_VIRTUAL_KEYS.into_iter().all(|code| {
            code.checked_sub(self.min_keycode)
                .and_then(|i| self.keys.get(usize::from(i)))
                == Some(&UNBOUND)
        })
    }

    /// Whether keycodes from one map mean the same on the other.
    #[must_use]
    pub fn compare(&self, other: &Self) -> KeymapMatch {
        match self.negotiate_host(other) {
            Ok(_) => KeymapMatch::Compatible,
            Err(reason) => reason,
        }
    }

    /// Freeze the shared keycodes in the host's own modifier convention.
    /// Filtering and subsequent local checks both use this exact snapshot.
    pub(super) fn negotiate_host(&self, host: &Self) -> Result<Self, KeymapMatch> {
        let viewer_pc = self.pc_map();
        let host_pc = host.pc_map();
        let different_modifiers = self.modifiers != host.modifiers;
        let both_hyper = self.virtual_hyper() && host.virtual_hyper();
        if different_modifiers {
            let hyper_changed = [viewer_pc, host_pc].contains(&Some(PcMap::SeparateHyper));
            let known_pair =
                viewer_pc.is_some() && host_pc.is_some() && (!hyper_changed || both_hyper);
            let cached_offer = host_pc.and_then(PcMap::alternate) == Some(self.modifiers)
                && self.omits_pc_virtuals();
            if !known_pair && !cached_offer {
                return Err(KeymapMatch::ModifiersDiffer);
            }
        }
        let pc_map = viewer_pc.is_some() || host_pc.is_some();
        let mut verified = host.clone();
        let mut shared = 0;
        let mut differing = Vec::new();
        for (keycode, key) in (host.min_keycode..=u8::MAX).zip(&mut verified.keys) {
            if *key == UNBOUND {
                continue;
            }
            let virtual_key =
                pc_map && (PC_VIRTUAL_KEYS.contains(&keycode) || (keycode == 207 && both_hyper));
            match self.key(keycode) {
                None => *key = UNBOUND,
                Some(mine) if mine != *key && !(virtual_key && different_modifiers) => {
                    differing.push(keycode);
                }
                Some(_) if virtual_key => *key = UNBOUND,
                Some(_) => shared += 1,
            }
        }
        if !differing.is_empty() {
            Err(KeymapMatch::KeysDiffer(differing))
        } else if shared < MIN_SHARED_KEYCODES {
            Err(KeymapMatch::TooFewShared(shared))
        } else {
            Ok(verified)
        }
    }

    /// Whether every keycode bound in `negotiated` still means the same here.
    ///
    /// Check local changes against a local snapshot, never re-negotiate
    /// against a peer while keys might be held.
    #[must_use]
    pub fn still_covers(&self, negotiated: &Self) -> bool {
        self.local_change(negotiated).is_none()
    }

    pub(super) fn local_change(&self, negotiated: &Self) -> Option<KeymapMatch> {
        if self.modifiers != negotiated.modifiers {
            return Some(KeymapMatch::ModifiersDiffer);
        }
        let changed: Vec<_> = (MIN_X11_KEYCODE..=u8::MAX)
            .filter(|&code| {
                negotiated
                    .key(code)
                    .is_some_and(|key| self.key(code) != Some(key))
            })
            .collect();
        (!changed.is_empty()).then_some(KeymapMatch::KeysDiffer(changed))
    }

    /// Digest of a bound keycode; `None` when unbound or outside the table.
    fn key(&self, keycode: u8) -> Option<[u8; KEY_DIGEST_LEN]> {
        let index = usize::from(keycode.checked_sub(self.min_keycode)?);
        self.keys
            .get(index)
            .copied()
            .filter(|digest| *digest != UNBOUND)
    }
}

/// Read the keymap of `display` (or `$DISPLAY`).
pub fn read_display(display: Option<&str>) -> RemoteResult<KeymapTable> {
    let (conn, _) = xbar_core::x11_connection::connect(display)?;
    KeymapTable::read(&conn)
}

/// Digest of one keycode's base symbols, or [`UNBOUND`].
///
/// The base is the first two levels of the first two groups -- the first four
/// columns of the core table, normalised as the core protocol defines: an
/// empty second group repeats the first, and a level-two `NoSymbol` repeats
/// level one. Later columns are left out on purpose: their meaning depends on
/// how wide the server made the table, which is exactly what differs between
/// otherwise identical desktops once a tool has rebound a spare keycode.
fn key_digest(row: &[u32]) -> [u8; KEY_DIGEST_LEN] {
    let column = |index: usize| row.get(index).copied().unwrap_or(NO_SYMBOL);
    let group = |first: u32, second: u32| (first, if second == NO_SYMBOL { first } else { second });
    let first = group(column(0), column(1));
    let second = if column(2) == NO_SYMBOL && column(3) == NO_SYMBOL {
        first
    } else {
        group(column(2), column(3))
    };
    if first == (NO_SYMBOL, NO_SYMBOL) && second == (NO_SYMBOL, NO_SYMBOL) {
        return UNBOUND;
    }
    let mut digest = Sha256::new();
    digest.update(KEY_DOMAIN);
    for keysym in [first.0, first.1, second.0, second.1] {
        digest.update(keysym.to_be_bytes());
    }
    let digest = digest.finalize();
    let mut key = [digest[0], digest[1], digest[2]];
    // A bound key must never read as unbound.
    if key == UNBOUND {
        key[KEY_DIGEST_LEN - 1] = 1;
    }
    key
}

/// Digest of the modifier map, independent of its padding width.
fn modifier_digest(keycodes_per_modifier: u8, keycodes: &[u8]) -> [u8; MODIFIER_DIGEST_LEN] {
    let mut digest = Sha256::new();
    digest.update(MODIFIER_DOMAIN);
    let width = usize::from(keycodes_per_modifier).max(1);
    for modifier in 0..8 {
        let mut bound: Vec<u8> = keycodes
            .get(modifier * width..(modifier + 1) * width)
            .unwrap_or_default()
            .iter()
            .copied()
            .filter(|&keycode| keycode != 0)
            .collect();
        bound.sort_unstable();
        bound.dedup();
        digest.update([u8::try_from(bound.len()).unwrap_or(u8::MAX)]);
        digest.update(&bound);
    }
    digest.finalize().into()
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(
        feature = "remote-wayland",
        any(
            feature = "backend-x11rb",
            feature = "backend-xcb",
            feature = "wayland-backends"
        )
    ))]
    #[test]
    fn native_desktop_map_negotiates_with_the_real_x11_desktop() {
        use xkbcommon::xkb;
        let x = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let core = read_display(Some(x.name())).unwrap();
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let map = |layout| {
            let xkb = xkb::Keymap::new_from_names(
                &ctx,
                "evdev",
                "pc105",
                layout,
                "",
                None,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
            .unwrap();
            KeymapTable::native(xkb.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1).as_bytes())
                .unwrap()
                .table
        };
        let us = map("us");
        assert_eq!(core.compare(&us), KeymapMatch::Compatible);
        assert_eq!(us.compare(&core), KeymapMatch::Compatible);
        let verified = core.negotiate_host(&us).unwrap();
        for code in [9, 37, 38, 50, 64, 108, 133] {
            assert!(verified.forwards_key(code));
        }
        for code in [203, 204, 207] {
            assert!(!verified.forwards_key(code));
            assert!(!us.forwards_key(code));
        }
        let de = map("de");
        assert_ne!(us.key(29), de.key(29)); // Y and Z are exchanged.
        assert_ne!(core.compare(&de), KeymapMatch::Compatible);
        assert!(KeymapTable::native(b"broken\0map").is_err());
    }

    const ESCAPE: u32 = 0xff1b;
    const SHIFT_L: u32 = 0xffe1;

    /// A 248-keycode US-like map: keycode `k` types keysym `0x100 + k`, with
    /// its shifted form one page up. `width` is the core table width.
    fn us_like(width: u8) -> Vec<u32> {
        let mut keysyms = Vec::new();
        for keycode in 8..=255_u32 {
            let mut row = vec![NO_SYMBOL; usize::from(width)];
            if keycode == 8 {
                // Unbound, like keycode 8 on an evdev keyboard.
            } else if keycode == 9 {
                row[0] = ESCAPE;
                row[2] = ESCAPE;
            } else if keycode < 200 {
                row[0] = 0x100 + keycode;
                row[1] = 0x200 + keycode;
                row[2] = 0x100 + keycode;
                row[3] = 0x200 + keycode;
                // Wider tables repeat the groups in later columns.
                let base = [row[0], row[1], row[2], row[3]];
                for (column, slot) in row.iter_mut().enumerate().skip(4) {
                    *slot = base[column % 4];
                }
            }
            keysyms.extend(row);
        }
        keysyms
    }

    /// Shift on keycodes 50 and 62, Control on 37: the evdev defaults.
    fn modifiers(width: u8) -> Vec<u8> {
        let mut map = vec![0_u8; 8 * usize::from(width)];
        map[0] = 50;
        map[1] = 62;
        map[2 * usize::from(width)] = 37;
        map
    }

    fn table(keysyms: &[u32], width: u8, modifier_width: u8) -> KeymapTable {
        KeymapTable::from_core(
            8,
            248,
            width,
            keysyms,
            modifier_width,
            &modifiers(modifier_width),
        )
    }

    fn rebind(keysyms: &mut [u32], width: u8, keycode: u32, row: &[u32]) {
        let start = (keycode as usize - 8) * usize::from(width);
        keysyms[start..start + usize::from(width)].fill(NO_SYMBOL);
        keysyms[start..start + row.len()].copy_from_slice(row);
    }

    #[test]
    fn the_same_layout_agrees_across_core_table_widths() {
        let narrow = table(&us_like(7), 7, 2);
        let wide = table(&us_like(15), 15, 4);
        assert_eq!(narrow.compare(&wide), KeymapMatch::Compatible);
    }

    /// The case found between two real desktops: spare keycodes rebound to
    /// CJK characters by a text-typing tool and never restored.
    #[test]
    fn leftover_bindings_on_spare_keycodes_do_not_disable_the_keyboard() {
        let viewer = table(&us_like(7), 7, 2);
        let mut polluted = us_like(15);
        for spare in [8, 210, 222] {
            rebind(
                &mut polluted,
                15,
                spare,
                &[0x1006ca1, 0xffe0, 0x100eeee, 0xffe0],
            );
        }
        let host = table(&polluted, 15, 2);
        assert_eq!(viewer.compare(&host), KeymapMatch::Compatible);
        assert_eq!(host.compare(&viewer), KeymapMatch::Compatible);
    }

    #[test]
    fn temporary_text_slots_are_neither_offered_nor_injected() {
        let with_text = |sym| {
            let mut keys = us_like(15);
            rebind(&mut keys, 15, 222, &[sym, KEY_F35, 0x0100_eeee, KEY_F35]);
            table(&keys, 15, 2)
        };
        let viewer = with_text(0x0100_6ca1);
        let host = with_text(0x0100_8fdb);
        let mut wire = Vec::new();
        viewer.encode_into(&mut wire);
        let offer = KeymapTable::decode(&wire).unwrap();
        assert_eq!(offer.key(222), None);
        assert!(!viewer.forwards_key(222));
        assert!(host.still_covers(&viewer));

        // An older peer can still advertise the slot as an ordinary key.
        let mut legacy = host.clone();
        legacy.keys[222 - 8] = key_digest(&[0x0100_5c55, KEY_F35, 0x0100_eeee, KEY_F35]);
        for (peer, local) in [(&offer, &host), (&offer, &legacy), (&legacy, &host)] {
            let shared = peer.negotiate_host(local).unwrap();
            assert!(shared.forwards_key(38));
            assert!(!shared.forwards_key(222));
        }
    }

    #[test]
    fn ordinary_unicode_keys_and_modifiers_remain_strict() {
        let mut keys = us_like(7);
        rebind(&mut keys, 7, 222, &[0x0100_6ca1]);
        let original = table(&keys, 7, 2);
        rebind(&mut keys, 7, 222, &[0x0100_8fdb, KEY_F35, 0x0100_eeee]);
        let changed = table(&keys, 7, 2);
        assert_eq!(
            original.compare(&changed),
            KeymapMatch::KeysDiffer(vec![222])
        );

        let marked = [0x0100_6ca1, KEY_F35, 0x0100_eeee, KEY_F35];
        rebind(&mut keys, 7, 222, &marked);
        let temporary = table(&keys, 7, 2);
        assert!(!temporary.still_covers(&changed));
        rebind(&mut keys, 7, 50, &marked);
        assert_eq!(
            temporary.compare(&table(&keys, 7, 2)),
            KeymapMatch::KeysDiffer(vec![50])
        );
    }

    #[test]
    fn a_key_bound_differently_on_both_sides_disables_the_keyboard() {
        let viewer = table(&us_like(7), 7, 2);
        let mut swapped = us_like(7);
        // QWERTZ: the keycodes for y and z trade places.
        rebind(&mut swapped, 7, 29, &[0x100 + 52, 0x200 + 52]);
        rebind(&mut swapped, 7, 52, &[0x100 + 29, 0x200 + 29]);
        let host = table(&swapped, 7, 2);
        assert_eq!(viewer.compare(&host), KeymapMatch::KeysDiffer(vec![29, 52]));
        assert_eq!(
            viewer.compare(&host).to_string(),
            "2 keys differ (keycodes 29, 52)"
        );
    }

    #[test]
    fn modifiers_must_match_exactly_but_not_their_padding() {
        let keysyms = us_like(7);
        let viewer = table(&keysyms, 7, 2);
        assert_eq!(
            viewer.compare(&table(&keysyms, 7, 4)),
            KeymapMatch::Compatible
        );
        let mut moved = modifiers(2);
        moved[1] = 66;
        let host = KeymapTable::from_core(8, 248, 7, &keysyms, 2, &moved);
        assert_eq!(viewer.compare(&host), KeymapMatch::ModifiersDiffer);
    }

    fn pc_table(level_five: bool) -> KeymapTable {
        let mut keys = us_like(7);
        let (symbol, map) = if level_five {
            (KEY_ISO_Level5_Shift, LEVEL_FIVE_MAP)
        } else {
            (KEY_Mode_switch, MODE_SWITCH_MAP)
        };
        rebind(&mut keys, 7, 203, &[symbol, NO_SYMBOL, symbol]);
        rebind(
            &mut keys,
            7,
            204,
            &[NO_SYMBOL, KEY_Alt_L, NO_SYMBOL, KEY_Alt_L],
        );
        KeymapTable::from_core(8, 248, 7, &keys, 4, map.as_flattened())
    }

    #[test]
    fn pc_hyper_outside_mod4_keeps_real_keys_strict_and_disables_all_three_virtuals() {
        let mut recent = pc_table(true);
        recent.modifiers = modifier_digest(4, SEPARATE_HYPER_MAP.as_flattened());
        recent.keys[207 - 8] = key_digest(&[NO_SYMBOL, KEY_Hyper_L]);
        assert!(recent.alternate_pc_offer().is_none());
        for mut other in [recent.clone(), pc_table(true), pc_table(false)] {
            other.keys[207 - 8] = recent.keys[207 - 8];
            for (a, b) in [(&recent, &other), (&other, &recent)] {
                let verified = a.negotiate_host(b).unwrap();
                assert!(b.still_covers(&verified));
                for code in [203, 204, 207] {
                    assert!(!a.forwards_key(code));
                    assert!(!verified.forwards_key(code));
                }
                for code in [38, 64, 108, 133] {
                    assert!(verified.forwards_key(code));
                }
            }
            other.keys[64 - 8] = key_digest(&[KEY_Alt_L]);
            assert_eq!(recent.compare(&other), KeymapMatch::KeysDiffer(vec![64]));
        }
        for code in [203, 204, 207] {
            let mut custom = recent.clone();
            custom.keys[code - 8] = key_digest(&[SHIFT_L]);
            assert!(custom.pc_map().is_none());
            assert!(custom.forwards_key(code as u8));
            assert_eq!(
                recent.compare(&custom),
                KeymapMatch::KeysDiffer(vec![code as u8])
            );
        }
        let mut changed = recent.clone();
        let mut physical = SEPARATE_HYPER_MAP;
        physical[6][1] = 135;
        changed.modifiers = modifier_digest(4, physical.as_flattened());
        assert_eq!(recent.compare(&changed), KeymapMatch::ModifiersDiffer);
    }

    #[test]
    fn pc_virtual_modifier_changes_preserve_physical_input_in_both_directions() {
        for level_five in [false, true] {
            let viewer = pc_table(level_five);
            let host = pc_table(!level_five);
            assert_ne!(viewer.modifiers, host.modifiers);
            assert_eq!(viewer.compare(&host), KeymapMatch::Compatible);
            assert!(!host.still_covers(&viewer), "local map changes stay strict");

            let mut wire = Vec::new();
            viewer.alternate_pc_offer().unwrap().encode_into(&mut wire);
            let offer = KeymapTable::decode(&wire).unwrap();
            assert_eq!(offer.modifiers, host.modifiers);
            assert_eq!(offer.compare(&host), KeymapMatch::Compatible);
            assert!(viewer.still_covers(&pc_table(level_five)));
            for code in MIN_X11_KEYCODE..=u8::MAX {
                if matches!(code, 203 | 204) {
                    assert!(!viewer.forwards_key(code));
                    assert!(!offer.forwards_key(code));
                    assert_eq!(offer.key(code), None);
                } else {
                    assert_eq!(offer.key(code), viewer.key(code));
                    assert_eq!(viewer.forwards_key(code), viewer.key(code).is_some());
                }
            }
        }
    }

    #[test]
    fn pc_compatibility_rejects_real_remaps_and_custom_virtual_slots() {
        let viewer = pc_table(true);
        let offer = viewer.alternate_pc_offer().unwrap();
        let mut host = pc_table(false);
        host.keys.swap(29 - 8, 52 - 8);
        for map in [&viewer, &offer] {
            assert_eq!(map.compare(&host), KeymapMatch::KeysDiffer(vec![29, 52]));
        }
        let mut moved = MODE_SWITCH_MAP;
        moved[2][0] = 66;
        host.modifiers = modifier_digest(4, moved.as_flattened());
        assert!(host.alternate_pc_offer().is_none());
        assert_eq!(viewer.compare(&host), KeymapMatch::ModifiersDiffer);
        assert_eq!(offer.compare(&host), KeymapMatch::ModifiersDiffer);
        for code in [203, 204] {
            let mut custom = pc_table(false);
            custom.keys[code - 8] = key_digest(&[SHIFT_L]);
            assert!(custom.alternate_pc_offer().is_none());
            assert_eq!(viewer.compare(&custom), KeymapMatch::ModifiersDiffer);
            assert!(custom.forwards_key(code as u8));
        }
        assert!(KeymapTable::empty().alternate_pc_offer().is_none());
    }

    #[test]
    fn cached_pc_offer_survives_host_upgrade_without_admitting_partial_aliases() {
        for level_five in [false, true] {
            let local = pc_table(level_five);
            let offer = local.alternate_pc_offer().unwrap();
            for host in [&local, &pc_table(!level_five)] {
                let approved = offer.negotiate_host(host).unwrap();
                assert!(host.still_covers(&approved));
                assert!(approved.forwards_key(38));
                assert!(!approved.forwards_key(203));
                assert!(!approved.forwards_key(204));
            }
            let mut partial = offer.clone();
            partial.keys[204 - 8] = key_digest(&[NO_SYMBOL, KEY_Alt_L]);
            assert_eq!(partial.compare(&local), KeymapMatch::ModifiersDiffer);
            partial.keys.truncate(203 - 8);
            assert_eq!(partial.compare(&local), KeymapMatch::ModifiersDiffer);
            let mut custom = local.clone();
            custom.keys[203 - 8] = key_digest(&[SHIFT_L]);
            assert_eq!(offer.compare(&custom), KeymapMatch::ModifiersDiffer);
            custom.keys.swap(29 - 8, 52 - 8);
            custom.keys[203 - 8] = local.keys[203 - 8];
            assert_eq!(
                offer.compare(&custom),
                KeymapMatch::KeysDiffer(vec![29, 52])
            );
        }
    }

    #[test]
    fn only_initially_shared_keys_can_be_injected_and_none_can_disappear() {
        let mut viewer = pc_table(true);
        let mut host = pc_table(false);
        viewer.keys[210 - 8] = key_digest(&[0x1005236]);
        host.keys[222 - 8] = key_digest(&[0x100eeee]);
        let approved = viewer.negotiate_host(&host).unwrap();
        assert!(host.still_covers(&approved));
        host.keys[210 - 8] = key_digest(&[ESCAPE]);
        host.keys[222 - 8] = UNBOUND;
        assert!(host.still_covers(&approved));
        for code in [203, 204, 210, 222] {
            assert!(!approved.forwards_key(code));
        }
        assert!(approved.forwards_key(38));
        host.keys[38 - 8] = UNBOUND;
        assert_eq!(
            host.local_change(&approved),
            Some(KeymapMatch::KeysDiffer(vec![38]))
        );
    }

    #[test]
    fn synthetic_pc_keys_do_not_count_towards_minimum_overlap() {
        let mut sparse = pc_table(true);
        sparse.keys[MIN_SHARED_KEYCODES..203 - 8].fill(UNBOUND);
        assert_eq!(sparse.compare(&sparse), KeymapMatch::TooFewShared(31));
    }

    #[test]
    fn a_missing_virtual_slot_cannot_make_the_other_one_forwardable() {
        let stock = pc_table(true);
        let mut partial = stock.clone();
        partial.keys[203 - 8] = UNBOUND;
        for (viewer, host) in [(&stock, &partial), (&partial, &stock)] {
            assert!(!viewer.negotiate_host(host).unwrap().forwards_key(204));
        }
        partial.keys[204 - 8] = key_digest(&[SHIFT_L]);
        assert_eq!(stock.compare(&partial), KeymapMatch::KeysDiffer(vec![204]));
    }

    #[test]
    fn core_shorthand_rows_normalise_to_their_full_form() {
        // "Escape" alone, "Escape NoSymbol Escape" and the full row agree.
        let full = key_digest(&[ESCAPE, ESCAPE, ESCAPE, ESCAPE]);
        assert_eq!(key_digest(&[ESCAPE]), full);
        assert_eq!(key_digest(&[ESCAPE, NO_SYMBOL, ESCAPE]), full);
        assert_ne!(key_digest(&[SHIFT_L]), full);
        assert_eq!(key_digest(&[]), UNBOUND);
        assert_eq!(key_digest(&[NO_SYMBOL; 7]), UNBOUND);
    }

    #[test]
    fn an_almost_empty_keymap_proves_nothing() {
        let mut sparse = vec![NO_SYMBOL; 248 * 7];
        rebind(&mut sparse, 7, 38, &[0x100 + 38, 0x200 + 38]);
        let sparse = table(&sparse, 7, 2);
        let viewer = table(&us_like(7), 7, 2);
        assert_eq!(viewer.compare(&sparse), KeymapMatch::TooFewShared(1));
    }

    #[test]
    fn a_spare_keycode_bound_mid_session_keeps_the_negotiated_map() {
        let negotiated = table(&us_like(7), 7, 2);
        let mut later = us_like(7);
        rebind(&mut later, 7, 222, &[0x1005236]);
        assert!(table(&later, 7, 2).still_covers(&negotiated));
        rebind(&mut later, 7, 38, &[0x1005236]);
        assert!(!table(&later, 7, 2).still_covers(&negotiated));
    }

    #[test]
    fn the_wire_form_round_trips_and_rejects_malformed_tables() {
        let keymap = table(&us_like(7), 7, 2);
        let mut wire = Vec::new();
        keymap.encode_into(&mut wire);
        assert_eq!(wire.len(), MAX_ENCODED_KEYMAP_LEN);
        assert_eq!(KeymapTable::decode(&wire).unwrap(), keymap);

        let mut empty = Vec::new();
        KeymapTable::empty().encode_into(&mut empty);
        assert!(KeymapTable::decode(&empty).unwrap().is_empty());

        assert!(KeymapTable::decode(&wire[..wire.len() - 1]).is_err());
        let mut below_range = wire.clone();
        below_range[0] = 7;
        assert!(KeymapTable::decode(&below_range).is_err());
        let mut past_255 = wire.clone();
        past_255[0] = 9;
        assert!(KeymapTable::decode(&past_255).is_err());
        let mut dirty_empty = empty.clone();
        dirty_empty[5] = 1;
        assert!(KeymapTable::decode(&dirty_empty).is_err());
    }
}
