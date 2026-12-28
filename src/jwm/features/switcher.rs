//! The Alt-Tab MRU window switcher.
//!
//! Hold Alt, tap Tab to walk the most-recently-used windows, let go of Alt
//! to switch to the highlighted one; Escape or a click elsewhere cancels,
//! and Delete (or a middle-click on a row) closes that window without
//! leaving the gesture. This file carries the gesture's pure logic —
//! eligibility, the first selection, row text, commit validation, row
//! removal — and the `Jwm` snapshot builder. The panel is an ordinary
//! system-UI list panel; the grabs and the key routing live in
//! `navigation.rs`, `input_handler.rs` and `event_dispatcher.rs`.

use super::window_query::{LiveFilter, Location};
use crate::backend::common_define::{Mods, keys};
use crate::core::models::{ClientKey, ClientState, MonitorKey};
use crate::jwm::Jwm;
use crate::jwm::features::search_terms::{
    directional_control, grapheme_tail, lowercase_key, pop_grapheme,
};
use crate::jwm::features::system_ui::{ListKind, RowData, SystemUiState};

/// Application names used for display may be truncated or shared by unrelated
/// classes. Keep the matching identity private and separate from the label.
#[derive(Clone, Debug)]
pub(crate) struct SwitcherApp {
    identity: String,
    label: String,
}

/// Group membership is frozen by managed key, never by the display label.
pub(crate) type SwitcherGroups = std::collections::HashMap<ClientKey, String>;

/// One window the gesture can land on. The list is built once when the
/// switcher opens: a window created mid-gesture gets no row, and one that
/// dies mid-gesture is caught by [`commit_disposition`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SwitcherEntry {
    pub window: u64,
    /// Managed instance captured at activation, even if the raw ID is recycled.
    pub client_key: ClientKey,
    pub title: String,
    pub class: String,
    /// WM_CLASS instance / app_id instance half — icon lookup falls back here
    /// when `class` alone misses a desktop entry.
    pub instance: String,
    /// The owning monitor's number, for the "screen N" marker on other heads.
    pub monitor: i32,
    pub on_selected_monitor: bool,
    /// Minimized windows keep their row: committing one restores it.
    pub minimized: bool,
}

/// The modifiers whose release commits the gesture. Shift is deliberately
/// absent: in Alt+Shift+Tab it is normal to let Shift go a moment before
/// Alt, and that must not end the gesture early.
pub(crate) fn release_commit_mods() -> Mods {
    Mods::ALT | Mods::SUPER | Mods::CONTROL
}

/// Use the same modifiers that own the gesture, even when the user has
/// rebound the switcher. Releasing any of several held modifiers commits.
pub(crate) fn keyboard_hint(held: Mods, grouped: bool) -> String {
    let release = release_label(held);
    let release = if release == "Enter" {
        "Enter".into()
    } else {
        format!("Release {release}")
    };
    if grouped {
        format!("1–9  select   {release}  switch    Tab  next app    Esc  cancel")
    } else {
        format!("1–9  select   {release}  switch    Del  close    Esc  cancel")
    }
}

pub(crate) fn release_label(held: Mods) -> &'static str {
    match held & release_commit_mods() {
        Mods::ALT => "Alt",
        Mods::SUPER => "Super",
        Mods::CONTROL => "Ctrl",
        mods if mods.is_empty() => "Enter",
        _ => "a modifier",
    }
}

/// Which modifier a released key stands for, when it is one the gesture can
/// be committed by. Anything else — Tab included — is not a commit signal.
pub(crate) fn modifier_of_keysym(keysym: u32) -> Option<Mods> {
    match keysym {
        keys::KEY_Alt_L | keys::KEY_Alt_R => Some(Mods::ALT),
        keys::KEY_Super_L | keys::KEY_Super_R => Some(Mods::SUPER),
        keys::KEY_Control_L | keys::KEY_Control_R => Some(Mods::CONTROL),
        _ => None,
    }
}

/// Whether a client earns a row: not shell chrome, not swallowed, and on one
/// of its monitor's active tags — or sticky, which shows everywhere.
/// Minimized clients keep their tags, so they stay eligible and interleave
/// with the visible ones in MRU order; committing such a row restores the
/// window. A scratchpad parked on no tag has `tags == 0` and drops out here.
///
/// A managed `_NET_WM_WINDOW_TYPE_DOCK` client (polybar, tint2, ...) is
/// shell chrome, not workspace content — the tags overview and the
/// minimized Dock leave it out for the same reason. It carries every tag
/// bit, so without the dock check it would get a row on every tag, and
/// committing that row would make the panel the selected client: the next
/// kill/zoom/float binding would act on the bar. A `_NET_WM_WINDOW_TYPE_DESKTOP`
/// client (a desktop icon layer) is floated onto every tag the same way.
fn switcher_eligible(state: &ClientState, active_tags: u32) -> bool {
    !state.is_dock
        && !state.is_desktop
        && !state.is_swallowed
        && (state.is_sticky || state.tags & active_tags != 0)
}

/// Where the highlight starts. Forward opens on the *previous* window — one
/// tap of Alt+Tab is the classic "go back" — backward on the oldest. `None`
/// means the gesture is a no-op: nothing to list, or a directionless call.
///
/// "Previous" is relative to the focused window, which heads the list when
/// there is one (`focused_is_first`). When nothing is focused — the
/// selected monitor's tag is empty, or every window on it is minimized —
/// the head is not the current window but the most recent one, and that is
/// where a forward tap lands.
pub(crate) fn initial_selection(
    len: usize,
    direction: i32,
    focused_is_first: bool,
) -> Option<usize> {
    if len == 0 || direction == 0 {
        return None;
    }
    Some(if direction > 0 {
        if focused_is_first { 1 % len } else { 0 }
    } else {
        len - 1
    })
}

/// Whether a key release ends the gesture, given the modifiers `held` when
/// the panel opened. A named gesture modifier commits only when its
/// logical mask is no longer down: another physical key may still hold it.
/// Without a post-release mask, retain the named keysym fallback.
/// For alternate modifier keysyms, only the mask can decide. Unrelated
/// named modifiers and ordinary keys never ask for a mask.
pub(crate) fn release_commits(
    held: Mods,
    keysym: u32,
    live_mods: impl FnOnce() -> Option<Mods>,
) -> bool {
    if held.is_empty() {
        return false;
    }
    if let Some(modifier) = modifier_of_keysym(keysym) {
        return held.contains(modifier) && live_mods().is_none_or(|down| !down.contains(modifier));
    }
    if !(keys::KEY_Shift_L..=keys::KEY_Hyper_R).contains(&keysym) {
        return false;
    }
    live_mods().is_some_and(|down| (held & down) != held)
}

/// What a button press over the open switcher panel does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitcherDecision {
    Key {
        keycode: u8,
        commit: bool,
        restore_pair: bool,
    },
    Pointer {
        button: u8,
        target: Option<(u64, ClientKey)>,
    },
}

/// One physical decision retains the modal grab through its release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwitcherPress {
    /// Button 1: commit the row under the pointer, or cancel when the press
    /// landed on no row at all.
    PickRow,
    /// Button 2: close the row under the pointer without leaving the gesture —
    /// the pointer twin of Delete / BackSpace. A miss on blank is inert (the
    /// expose grid's middle-click shape), not a cancel.
    CloseRow,
    /// The wheel: step the highlight by this much without committing, the
    /// way it browses every other panel the grab hands presses to.
    Browse(isize),
    /// Any other real click: the gesture ends.
    Cancel,
}

/// Decide a press from its X11 button number.
///
/// The panel holds a button grab, so X11 delivers the wheel (buttons 4-7)
/// here as presses alongside the real clicks. Folding those into "anything
/// but button 1 cancels" would let a stray scroll — a touchpad flick while
/// the modifier is still held — throw away the switch the user is in the
/// middle of making; a scroll asks to *browse*, which is exactly what the
/// same wheel does over the control center, the launcher and the layout
/// picker. Vertical (4/5) and horizontal (6/7) wheels both step the
/// highlight — Left/Right keyboard twins. Same rule, same reason as
/// `input_handler::toast_press`: the wheel is not a click. Middle-click
/// closes the pointed row the way Delete closes the highlight and expose's
/// middle-click closes a cell; right-click and other buttons still cancel.
pub(crate) fn switcher_press(button: u8) -> SwitcherPress {
    match button {
        1 => SwitcherPress::PickRow,
        2 => SwitcherPress::CloseRow,
        4 | 6 => SwitcherPress::Browse(-1),
        5 | 7 => SwitcherPress::Browse(1),
        _ => SwitcherPress::Cancel,
    }
}

/// One row's text, in the launcher's window-row format: icon, the title
/// (capped), the class when it adds information, and where the window is
/// when that is not "right here" — a "minimised" marker on rows a commit
/// restores, a "screen N" marker on the other heads.
pub(crate) fn switcher_row(entry: &SwitcherEntry) -> String {
    switcher_label(
        &entry.title,
        &entry.class,
        entry.monitor,
        entry.on_selected_monitor,
        entry.minimized,
    )
}

fn switcher_label(
    title: &str,
    class: &str,
    monitor: i32,
    on_selected_monitor: bool,
    minimized: bool,
) -> String {
    super::launcher::window_row_text(
        title,
        class,
        None,
        Location {
            monitor,
            on_selected_monitor,
            visible: !minimized,
            minimized,
            ..Default::default()
        },
    )
}

/// One row's icon: class then instance through the shared cached resolver —
/// the same source the launcher / bars use. A miss is cached there, so a
/// window without a desktop entry costs one bounded lookup per session, and
/// the row keeps its generic glyph prefix: no empty hole.
pub(crate) fn switcher_row_icon(entry: &SwitcherEntry) -> Option<String> {
    crate::jwm::features::launcher::resolve_window_icon(&entry.class, &entry.instance)
}

#[cfg(test)]
mod switcher_icon_contract {
    #[test]
    fn switcher_row_icon_passes_instance_to_the_resolver() {
        // Pin the call shape: instance must not be dropped as "".
        const SOURCE: &str = include_str!("switcher.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();
        let body = compact
            .split_once("fnswitcher_row_icon(")
            .expect("switcher_row_icon")
            .1
            .split_once("modswitcher_icon_contract")
            .expect("end of switcher_row_icon before its pin module")
            .0;
        assert!(
            body.contains("resolve_window_icon(&entry.class,&entry.instance)"),
            "switcher icons must fall back through instance"
        );
    }
}

/// The commit-time state of a snapshotted window, as the live session
/// answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitWindowState {
    /// Still showing — focus it directly.
    Visible,
    /// Still minimized — restore it through the shared transition, then focus.
    Minimized,
}

/// What a commit should do with the highlighted row. The snapshot is frozen
/// at activation, so a window that closed or moved off every active tag
/// while the modifier was held fails the re-check and the gesture degrades
/// to a cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitDisposition<T> {
    Focus(T),
    RestoreAndFocus(T),
    Cancel,
}

/// Resolve the highlighted row against live state: `window_state` answers
/// [`CommitWindowState`] for a snapshotted window, `None` when it no longer
/// resolves to anything switchable.
pub(crate) fn commit_disposition<T: Copy>(
    selected: Option<T>,
    window_state: impl Fn(T) -> Option<CommitWindowState>,
) -> CommitDisposition<T> {
    match selected.and_then(|window| window_state(window).map(|state| (window, state))) {
        Some((window, CommitWindowState::Visible)) => CommitDisposition::Focus(window),
        Some((window, CommitWindowState::Minimized)) => CommitDisposition::RestoreAndFocus(window),
        None => CommitDisposition::Cancel,
    }
}

impl SystemUiState {
    fn switcher_query_key(&self) -> String {
        match self {
            Self::ListPanel {
                kind: ListKind::SwitcherCards { .. },
                query,
                ..
            } => lowercase_key(query),
            _ => String::new(),
        }
    }

    /// A scope can reuse the snapshot without starting text input.
    /// Backspace must never turn into window-close at the end of an edit.
    pub(crate) fn switcher_search_total(&self) -> Option<usize> {
        match self {
            Self::ListPanel {
                kind: ListKind::SwitcherCards { editing: true, .. },
                source_rows: Some(source),
                ..
            } => Some(source.len()),
            _ => None,
        }
    }

    pub(crate) fn switcher_decision(&self) -> Option<SwitcherDecision> {
        match self {
            Self::ListPanel {
                kind: ListKind::SwitcherCards { decision, .. },
                ..
            } => *decision,
            _ => None,
        }
    }

    pub(crate) fn set_switcher_decision(&mut self, next: Option<SwitcherDecision>) -> bool {
        if let Self::ListPanel {
            kind: ListKind::SwitcherCards { decision, .. },
            ..
        } = self
        {
            *decision = next;
            true
        } else {
            false
        }
    }

    fn select_switcher_card_target(&mut self, visual_row: usize) -> Option<(u64, ClientKey)> {
        self.switcher_card_rows()?;
        self.visible_row_target(visual_row)?;
        // The pointer and numbered badges refer to the same frozen page.
        // General list selection resumes keyboard following and would move
        // the page when clicking its first card from the selected tail.
        self.select_switcher_row(visual_row);
        self.selected_switcher_target()
    }

    /// Point at a numbered window without committing. Keep the displayed
    /// page steady: otherwise pressing 1 after End could scroll the list up
    /// and a repeated key would select a different window each time.
    pub(crate) fn select_switcher_row(&mut self, ordinal: usize) -> bool {
        if ordinal >= 9 {
            return false;
        }
        // Like the launcher, start at the first fully visible row.
        let visual_row = ordinal + usize::from(self.pointer_scroll_fraction() > 0.0);
        let Some(target) = self.visible_row_target(visual_row) else {
            return false;
        };
        let Self::ListPanel {
            kind,
            selected,
            list_scroll,
            ..
        } = self
        else {
            return false;
        };
        if !kind.is_switcher() || *selected == target {
            return false;
        }
        // Switchers have one visual row per window, with no action strips.
        list_scroll.get_or_insert((target - visual_row) as f64);
        *selected = target;
        true
    }

    /// Drop the highlighted row because Delete closed its window mid-gesture.
    /// The highlight keeps its index, so the next-oldest window slides under
    /// it — a highlight on the closed tail clamps onto the new tail — and
    /// the surviving rows keep their MRU-snapshot order. Returns the row's
    /// window and whether that emptied the list: the opener refuses an empty
    /// list, so the caller ends the gesture rather than show one. `None`
    /// means this panel is not the switcher and nothing was touched.
    pub(crate) fn remove_selected_switcher_row(&mut self) -> Option<(u64, bool)> {
        let Self::ListPanel {
            kind,
            rows,
            row_icons,
            source_rows,
            selected,
            ..
        } = self
        else {
            return None;
        };
        if !kind.is_switcher() {
            return None;
        }
        let window = match rows.get(*selected).map(|row| &row.data) {
            Some(RowData::WindowSwitcher { window, .. }) => *window,
            _ => return None,
        };
        let removed = rows.remove(*selected);
        if let Some(source) = source_rows {
            // Middle-click can close a filtered card. A subsequent query
            // must not bring it back while the client is still exiting.
            *source = source
                .iter()
                .filter(|row| row.data != removed.data)
                .cloned()
                .collect();
        }
        // The icons ride beside the rows; dropping one without the other
        // would misalign every row below it.
        if *selected < row_icons.len() {
            row_icons.remove(*selected);
        }
        if *selected >= rows.len() {
            *selected = rows.len().saturating_sub(1);
        }
        let searching = matches!(kind, ListKind::SwitcherCards { editing: true, .. });
        // Closing the last isolated card ends the gesture. Never substitute
        // an unrelated window from the underlying unfiltered snapshot.
        Some((
            window,
            rows.is_empty() && (!searching || source_rows.as_ref().is_none_or(|s| s.is_empty())),
        ))
    }
}

/// A title stays a single bounded line even when a client supplied control
/// characters or many paragraphs. Layout still performs pixel-width fitting.
fn card_label(value: &str, limit: usize) -> String {
    let mut label = String::with_capacity(value.len().min(limit));
    let mut space = false;
    let mut count = 0;
    for ch in value.chars() {
        if ch.is_whitespace() {
            space = !label.is_empty();
        } else if !ch.is_control() && !directional_control(ch) {
            if space {
                if count == limit {
                    break;
                }
                label.push(' ');
                count += 1;
                space = false;
            }
            label.push(ch);
            if count == limit {
                // Include one extra scalar to see if the boundary falls
                // inside an extended grapheme before dropping the overflow.
                pop_grapheme(&mut label);
                break;
            }
            count += 1;
        }
    }
    label.truncate(label.trim_end().len());
    label
}

/// Preserve the path marker for pixel fitting and the document name at
/// the other end, even if the directory alone exceeds the title limit.
pub(super) fn card_title(value: &str) -> String {
    const LIMIT: usize = 200;
    let value = value.trim();
    if let Some(prefix) = ["/", "~/"]
        .into_iter()
        .find(|&prefix| value.starts_with(prefix))
        && value.chars().nth(LIMIT).is_some()
    {
        let keep = LIMIT - prefix.len() - 1;
        return format!("{prefix}…{}", card_label(grapheme_tail(value, keep), keep));
    }
    card_label(value, LIMIT)
}

fn application_name(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && !value.eq_ignore_ascii_case("unknown")).then_some(value)
}

/// Use the same fallback and single-line limit on every window card.
pub(super) fn card_application_label(class: &str, instance: &str) -> String {
    application_name(class)
        .or_else(|| application_name(instance))
        .map(|name| card_label(name, 80))
        .unwrap_or_default()
}

/// Unknown applications each retain their own identity. Class and instance
/// namespaces are distinct, matching the existing application switcher scope.
pub(super) fn card_application(class: &str, instance: &str, window: u64) -> String {
    let (prefix, name) = if let Some(class) = application_name(class) {
        ("class:", class)
    } else if let Some(instance) = application_name(instance) {
        ("instance:", instance)
    } else {
        return format!("window:{window}");
    };
    let mut id = String::with_capacity(prefix.len() + name.len());
    id.push_str(prefix);
    id.push_str(name);
    id.make_ascii_lowercase();
    id
}

impl Jwm {
    /// Retain X11's keyboard grab until its closing key receives key-up.
    /// A fresh operation cancels an older unfinished key decision.
    pub(crate) fn switcher_key_decision(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        keycode: u8,
        keysym: u32,
        repeat: bool,
        restore_pair: bool,
    ) -> bool {
        if self.features.system_ui.switcher_card_rows().is_none() {
            return false;
        }
        if self.switcher_header_held() {
            if keysym == keys::KEY_Escape {
                self.cancel_switcher_app_press(backend);
            }
            return true;
        }
        match self.features.system_ui.switcher_decision() {
            Some(SwitcherDecision::Pointer { button, .. }) => {
                if keysym == keys::KEY_Escape {
                    self.features.system_ui.set_switcher_decision(Some(
                        SwitcherDecision::Pointer {
                            button,
                            target: None,
                        },
                    ));
                }
                return true;
            }
            Some(SwitcherDecision::Key { keycode: held, .. }) if repeat || held == keycode => {
                return true;
            }
            Some(_) => {
                self.features.system_ui.set_switcher_decision(None);
            }
            None => {}
        }
        // A failed lookup is editable. Do not defer an empty Enter to
        // key-up on X11, where it would otherwise dismiss the gesture.
        if matches!(keysym, keys::KEY_Return | keys::KEY_KP_Enter)
            && self.features.system_ui.switcher_search_total().is_some()
            && self.features.system_ui.selected_switcher_target().is_none()
        {
            return true;
        }
        if !repeat
            && backend.key_ops().modal_key_release_needs_grab()
            && matches!(
                keysym,
                keys::KEY_Escape | keys::KEY_Return | keys::KEY_KP_Enter
            )
        {
            self.features
                .system_ui
                .set_switcher_decision(Some(SwitcherDecision::Key {
                    keycode,
                    commit: keysym != keys::KEY_Escape,
                    restore_pair,
                }));
            return true;
        }
        false
    }

    pub(crate) fn switcher_decision_release(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        keycode: u8,
    ) -> bool {
        match self.features.system_ui.switcher_decision() {
            Some(SwitcherDecision::Key {
                keycode: held,
                commit,
                restore_pair,
            }) if held == keycode => {
                if backend.key_ops().modal_key_still_down(keycode) {
                    return true;
                }
                self.features.system_ui.set_switcher_decision(None);
                if commit {
                    let result = if restore_pair {
                        self.commit_window_switcher_pair(backend)
                    } else {
                        self.commit_window_switcher(backend)
                    };
                    if let Err(error) = result {
                        log::error!("Window switcher commit failed: {error}");
                    }
                } else {
                    self.cancel_window_switcher(backend);
                }
                true
            }
            // A modifier can be released while a card or closing key remains
            // held. Its release cannot commit a second, unrelated selection.
            Some(_) => true,
            None => false,
        }
    }

    /// A release of the opening modifier during a filter press cancels.
    /// Keep the grab until button-up so it cannot reach the window below.
    pub(crate) fn cancel_switcher_app_press(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
    ) -> bool {
        if !self.switcher_header_held() {
            return false;
        }
        self.features.system_ui_button_down = None;
        self.features
            .system_ui
            .set_switcher_decision(Some(SwitcherDecision::Pointer {
                button: 1,
                target: None,
            }));
        backend.compositor_set_system_ui_buttons(Default::default());
        true
    }

    pub(crate) fn switcher_pointer_decision(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        button: u8,
    ) -> bool {
        use crate::backend::api::SystemUiHitTarget;
        if self.features.system_ui.switcher_card_rows().is_none() {
            return false;
        }
        if self.switcher_header_held() {
            if button == 3 {
                self.cancel_switcher_app_press(backend);
            }
            return true;
        }
        if let Some(SwitcherDecision::Pointer { button: held, .. }) =
            self.features.system_ui.switcher_decision()
        {
            if button == 3 {
                self.features
                    .system_ui
                    .set_switcher_decision(Some(SwitcherDecision::Pointer {
                        button: held,
                        target: None,
                    }));
            }
            // The first press keeps ownership. A second button or wheel
            // cannot close a different client while that decision is held.
            return true;
        }
        if button == 2 && self.switcher_grouped() {
            return true;
        }
        if !matches!(button, 1 | 3) {
            return false;
        }
        let target = if button == 1 {
            let (x, y) = self.last_mouse_root;
            match backend.compositor_system_ui_hit_test(x, y) {
                hit @ (SystemUiHitTarget::SwitcherApp | SystemUiHitTarget::SwitcherGroup)
                    if self.features.system_ui.switcher_decision().is_none() =>
                {
                    let filter = hit.button();
                    self.features.system_ui_button_down = filter;
                    backend.compositor_set_system_ui_hover(None);
                    backend.compositor_set_system_ui_buttons(
                        crate::backend::api::SystemUiButtonState {
                            hovered: filter,
                            pressed: filter,
                        },
                    );
                    return true;
                }
                SystemUiHitTarget::Item(row, _) => self
                    .features
                    .system_ui
                    .select_switcher_card_target(row)
                    .filter(|&(window, key)| self.switcher_action_target(window, key).is_some()),
                _ => None,
            }
        } else {
            None
        };
        self.features
            .system_ui
            .set_switcher_decision(Some(SwitcherDecision::Pointer { button, target }));
        self.sync_system_ui(backend);
        true
    }

    pub(crate) fn release_switcher_pointer(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        button: u8,
    ) -> bool {
        use crate::backend::api::SystemUiHitTarget;
        let Some(SwitcherDecision::Pointer {
            button: held,
            target,
        }) = self.features.system_ui.switcher_decision()
        else {
            return false;
        };
        if held != button {
            return true;
        }
        self.features.system_ui.set_switcher_decision(None);
        let (x, y) = self.last_mouse_root;
        let hit =
            if let SystemUiHitTarget::Item(row, _) = backend.compositor_system_ui_hit_test(x, y) {
                self.features.system_ui.select_switcher_card_target(row)
            } else {
                None
            };
        if target.is_some() && target == hit {
            if let Err(error) = self.commit_window_switcher(backend) {
                log::error!("Window switcher pointer commit failed: {error}");
            }
        } else {
            self.cancel_window_switcher(backend);
        }
        true
    }

    pub(crate) fn switcher_header_held(&self) -> bool {
        use crate::backend::api::SystemUiButton;
        matches!(
            self.features.system_ui_button_down,
            Some(SystemUiButton::SwitcherApp | SystemUiButton::SwitcherGroup)
        )
    }

    fn switcher_header_shortcut(&self, key: u32, mods: Mods) -> bool {
        mods == self.features.window_switcher_mods
            && crate::jwm::input_handler::switcher_binding_step(&self.key_bindings, key, mods)
                .is_none()
    }

    pub(crate) fn switcher_app_shortcut(&self, mods: Mods) -> bool {
        self.switcher_header_shortcut(keys::KEY_F2, mods)
    }

    pub(crate) fn switcher_group_shortcut(&self, mods: Mods) -> bool {
        self.switcher_header_shortcut(keys::KEY_F3, mods)
    }

    pub(crate) fn switcher_grouped(&self) -> bool {
        self.features.switcher_groups.is_some() && self.features.switcher_app.is_none()
    }

    /// Collapse after filtering so a match on a background document can
    /// represent its application. F2 temporarily expands a single group.
    pub(crate) fn toggle_switcher_groups(&mut self) -> bool {
        if self.features.snap_assist.is_some()
            || self.touchpad_switcher_active()
            || self.features.switcher_app.is_some()
            || self.features.system_ui.switcher_decision().is_some()
        {
            return false;
        }
        let SystemUiState::ListPanel {
            kind:
                ListKind::SwitcherCards {
                    application_only: false,
                    ..
                },
            rows,
            source_rows,
            ..
        } = &self.features.system_ui
        else {
            return false;
        };
        self.features.switcher_groups = if self.switcher_grouped() {
            None
        } else {
            // Group membership survives subsequent edits, including clearing
            // the search. Freeze the entire eligible opening set here.
            let all = LiveFilter::parse("");
            Some(
                source_rows
                    .as_deref()
                    .unwrap_or(rows)
                    .iter()
                    .filter_map(|row| self.live_switcher_application(&row.data, &all))
                    .collect(),
            )
        };
        self.rebuild_switcher_results();
        true
    }

    /// Walk the requested applications in opening order. A page of badges
    /// and backtick navigation use the same live eligibility and search checks.
    fn visit_switcher_members<'a>(
        &'a self,
        filter: &LiveFilter<'_>,
        slot_for: impl Fn(&str) -> Option<usize>,
        mut visit: impl FnMut(usize, ClientKey, &'a super::system_ui::ListRow),
    ) {
        let (
            Some(groups),
            SystemUiState::ListPanel {
                source_rows: Some(source),
                ..
            },
        ) = (&self.features.switcher_groups, &self.features.system_ui)
        else {
            return;
        };
        for row in source.iter() {
            let RowData::WindowSwitcher { window, client_key } = row.data else {
                continue;
            };
            let Some(slot) = groups.get(&client_key).and_then(|id| slot_for(id)) else {
                continue;
            };
            if let Some(key) = self.matching_switcher_client(window, client_key, filter) {
                visit(slot, key, row);
            }
        }
    }

    /// Temporarily isolate the highlighted app, independently of search words.
    /// Use the same immutable MRU set as search, including hidden pages.
    pub(crate) fn toggle_switcher_app(&mut self) -> bool {
        if self.features.snap_assist.is_some()
            || self.touchpad_switcher_active()
            || self.features.system_ui.switcher_decision().is_some()
            || !matches!(
                self.features.system_ui.switcher_card_rows(),
                Some((false, _, _))
            )
        {
            return false;
        }
        self.features.switcher_app = if self.features.switcher_app.is_some() {
            None
        } else {
            let Some((window, client_key)) = self.features.system_ui.selected_switcher_target()
            else {
                return false;
            };
            let Some(key) = self.switcher_action_target(window, client_key) else {
                return false;
            };
            let client = &self.state.clients[key];
            let label = card_application_label(&client.class, &client.instance);
            if label.is_empty() {
                return false;
            }
            Some(SwitcherApp {
                identity: card_application(&client.class, &client.instance, window),
                label,
            })
        };
        self.rebuild_switcher_results();
        true
    }

    /// Edit within the opening MRU snapshot. The gesture's modifier is
    /// already spoken for, so only additional modifiers select edit commands.
    pub(crate) fn switcher_search_revision(
        &self,
        key: u32,
        mods: Mods,
    ) -> Option<super::system_ui::QueryRevision> {
        use super::system_ui::QueryRevision;

        if self.features.snap_assist.is_some()
            || self.touchpad_switcher_active()
            || self.features.system_ui.switcher_search_total().is_none()
            || crate::jwm::input_handler::switcher_binding_step(&self.key_bindings, key, mods)
                .is_some()
        {
            return None;
        }
        let extra = mods - self.features.window_switcher_mods;
        match key {
            keys::KEY_z if extra == Mods::CONTROL => Some(QueryRevision::Undo),
            keys::KEY_y if extra == Mods::CONTROL => Some(QueryRevision::Redo),
            keys::KEY_z if extra == (Mods::CONTROL | Mods::SHIFT) => Some(QueryRevision::Redo),
            _ => None,
        }
    }

    pub(crate) fn switcher_search_history_hint(&self) -> Option<&'static str> {
        let SystemUiState::ListPanel { query_history, .. } = &self.features.system_ui else {
            return None;
        };
        let ctrl = self.features.window_switcher_mods | Mods::CONTROL;
        let undo =
            query_history.can_undo() && self.switcher_search_revision(keys::KEY_z, ctrl).is_some();
        let redo =
            query_history.can_redo() && self.switcher_search_revision(keys::KEY_y, ctrl).is_some();
        let redo_shift = query_history.can_redo()
            && self
                .switcher_search_revision(keys::KEY_z, ctrl | Mods::SHIFT)
                .is_some();
        match (undo, redo, redo_shift) {
            (true, true, _) => Some("Ctrl+Z undo · Ctrl+Y redo"),
            (true, false, true) => Some("Ctrl+Z undo · Ctrl+Shift+Z redo"),
            (true, false, false) => Some("Ctrl+Z undo"),
            (false, true, _) => Some("Ctrl+Y redo"),
            (false, false, true) => Some("Ctrl+Shift+Z redo"),
            (false, false, false) => None,
        }
    }

    pub(crate) fn edit_switcher_search(&mut self, key: u32, mods: Mods) -> bool {
        if self.features.snap_assist.is_some()
            || self.touchpad_switcher_active()
            || (!matches!(key, keys::KEY_BackSpace | keys::KEY_Delete)
                && crate::jwm::input_handler::switcher_binding_step(&self.key_bindings, key, mods)
                    .is_some())
        {
            return false;
        }
        let revision = self.switcher_search_revision(key, mods);
        let extra = mods - self.features.window_switcher_mods;
        let SystemUiState::ListPanel {
            kind:
                ListKind::SwitcherCards {
                    editing: text_input,
                    decision: None,
                    ..
                },
            query,
            query_history,
            ..
        } = &mut self.features.system_ui
        else {
            return false;
        };
        let editing = *text_input;
        if let Some(revision) = revision {
            if !query_history.revise(query, revision) {
                return true;
            }
        } else if (key == keys::KEY_f && extra == Mods::CONTROL)
            || (key == keys::KEY_slash && extra.is_empty() && !editing)
        {
            if editing {
                return true;
            }
        } else if editing && matches!(key, keys::KEY_BackSpace | keys::KEY_Delete) {
            if extra.contains(Mods::CONTROL) {
                query_history.delete_word(query);
            } else {
                query_history.backspace(query);
            }
        } else if editing && extra == Mods::CONTROL && matches!(key, keys::KEY_w | keys::KEY_u) {
            if key == keys::KEY_w {
                query_history.delete_word(query);
            } else {
                query_history.clear(query);
            }
        } else {
            if !(extra - Mods::SHIFT).is_empty()
                || matches!(key, keys::KEY_grave | keys::KEY_asciitilde)
            {
                return false;
            }
            let Some(ch) = Self::system_ui_char(key, extra) else {
                return false;
            };
            // Keep the numbered shortcuts available until a search starts.
            if !editing && !ch.is_alphabetic() && !matches!(ch, '-' | '－' | '"' | '“') {
                return false;
            }
            if !query_history.push(query, ch) {
                return true;
            }
        }
        *text_input = true;
        self.rebuild_switcher_results();
        true
    }

    fn rebuild_switcher_results(&mut self) {
        let selected_before = self.features.system_ui.selected_switcher_target();
        let SystemUiState::ListPanel {
            rows,
            source_rows,
            query,
            ..
        } = &mut self.features.system_ui
        else {
            return;
        };
        let query = lowercase_key(query);
        let filter = LiveFilter::parse(&query);
        let source = source_rows
            .get_or_insert_with(|| {
                // Keep only identities. Rebuild metadata from live clients
                // after each edit, including when restoring filtered-out rows.
                let mut snapshot = std::mem::take(rows);
                for row in &mut snapshot {
                    row.text.clear();
                }
                snapshot.into()
            })
            .clone();
        let mut next = Vec::new();
        let mut selection = 0;
        let mut positions = std::collections::HashMap::new();
        for row in source.iter() {
            let RowData::WindowSwitcher { window, client_key } = row.data else {
                continue;
            };
            if self
                .matching_switcher_client(window, client_key, &filter)
                .is_none()
            {
                continue;
            }
            let chosen = selected_before == Some((window, client_key));
            if let Some(groups) = &self.features.switcher_groups
                && self.features.switcher_app.is_none()
            {
                let Some(identity) = groups.get(&client_key) else {
                    continue;
                };
                let position = *positions.entry(identity).or_insert(next.len());
                if position < next.len() {
                    if chosen {
                        next[position] = row.clone();
                        selection = position;
                    }
                    continue;
                }
            }
            if chosen {
                selection = next.len();
            }
            next.push(row.clone());
        }
        if let SystemUiState::ListPanel {
            rows,
            selected,
            row_icons,
            list_scroll,
            ..
        } = &mut self.features.system_ui
        {
            *rows = next;
            *selected = selection;
            *list_scroll = None;
            row_icons.clear();
        }
    }

    /// Refresh only the frozen keyboard card rows. A replaced or ineligible
    /// instance loses every metadata channel, including the ordinary-list
    /// fallback and asynchronously decoded application icon.
    pub(crate) fn refresh_switcher_metadata(&mut self) {
        if self.touchpad_switcher_active() {
            return;
        }
        let Some((_, rows, _)) = self.features.system_ui.switcher_card_rows() else {
            return;
        };
        let query = self.features.system_ui.switcher_query_key();
        let filter = LiveFilter::parse(&query);
        let updates: Vec<_> = rows
            .iter()
            .map(|row| {
                match row.data {
                    RowData::WindowSwitcher { window, client_key } => self
                        .matching_switcher_client(window, client_key, &filter)
                        .and_then(|key| {
                            let client = self.state.clients.get(key)?;
                            let monitor = self.state.monitors.get(client.mon?)?;
                            Some((
                                switcher_label(
                                    &client.name,
                                    &client.class,
                                    monitor.num,
                                    client.mon == self.state.sel_mon,
                                    client.state.is_hidden,
                                ),
                                super::launcher::resolve_window_icon(
                                    &client.class,
                                    &client.instance,
                                ),
                            ))
                        }),
                    _ => None,
                }
                .unwrap_or_else(|| ("Unavailable window".into(), None))
            })
            .collect();
        if let SystemUiState::ListPanel {
            rows, row_icons, ..
        } = &mut self.features.system_ui
        {
            let mut icons = Vec::with_capacity(updates.len());
            for (row, (text, icon)) in rows.iter_mut().zip(updates) {
                if row.text != text {
                    row.text = text;
                }
                icons.push(icon);
            }
            if *row_icons != icons {
                *row_icons = icons;
            }
        }
    }

    /// The ordinal badge and keyboard navigation must agree even after
    /// retagging, a monitor lock or a client ID being reused.
    fn live_switcher_application(
        &self,
        data: &RowData,
        filter: &LiveFilter<'_>,
    ) -> Option<(ClientKey, String)> {
        let &RowData::WindowSwitcher { window, client_key } = data else {
            return None;
        };
        let key = self.matching_switcher_client(window, client_key, filter)?;
        let client = &self.state.clients[key];
        Some((
            key,
            card_application(&client.class, &client.instance, window),
        ))
    }

    /// Walk peers of the highlighted card across the frozen MRU list.
    /// Keep the full list in place so Tab immediately resumes normal browsing.
    pub(crate) fn cycle_switcher_application(&mut self, backwards: bool) -> bool {
        let SystemUiState::ListPanel {
            kind:
                ListKind::SwitcherCards {
                    application_only: false,
                    decision: None,
                    ..
                },
            rows,
            selected,
            ..
        } = &self.features.system_ui
        else {
            return false;
        };
        if self.features.snap_assist.is_some() || self.touchpad_switcher_active() {
            return false;
        }
        let query = self.features.system_ui.switcher_query_key();
        let filter = LiveFilter::parse(&query);
        let Some((_, origin)) = rows
            .get(*selected)
            .and_then(|row| self.live_switcher_application(&row.data, &filter))
        else {
            return false;
        };
        if self.switcher_grouped() {
            let mut members = Vec::new();
            self.visit_switcher_members(
                &filter,
                |app| (app == origin).then_some(*selected),
                |_, _, row| members.push(row),
            );
            let Some(current) = members
                .iter()
                .position(|row| row.data == rows[*selected].data)
            else {
                return false;
            };
            if members.len() < 2 {
                return false;
            }
            let delta = if backwards { members.len() - 1 } else { 1 };
            let next = (*members[(current + delta) % members.len()]).clone();
            if let SystemUiState::ListPanel { rows, selected, .. } = &mut self.features.system_ui {
                rows[*selected] = next;
                return true;
            }
            return false;
        }
        for step in 1..rows.len() {
            let offset = if backwards { rows.len() - step } else { step };
            let candidate = &rows[(*selected + offset) % rows.len()];
            if self
                .live_switcher_application(&candidate.data, &filter)
                .is_some_and(|(_, app)| app == origin)
            {
                self.features.system_ui.move_selection(offset as isize);
                return true;
            }
        }
        false
    }

    /// Project the frozen MRU IDs into the existing visible slice. A stale
    /// managed instance receives an inert placeholder rather than another
    /// window's pixels, title or application identity.
    pub(crate) fn switcher_cards(&self) -> Option<crate::backend::api::SwitcherCards> {
        use crate::backend::api::{SwitcherCard, SwitcherCards};
        use std::collections::HashMap;
        if self.touchpad_switcher_active() {
            return None;
        }
        let (application_only, rows, visible) = self.features.system_ui.switcher_card_rows()?;
        let cycle_shortcut = !application_only
            && self.features.switcher_app.is_none()
            && self.features.snap_assist.is_none()
            && crate::jwm::input_handler::switcher_binding_step(
                &self.key_bindings,
                keys::KEY_grave,
                self.features.window_switcher_mods,
            )
            .is_none();
        // Assign each live application a small index. Count every row but
        // retain just the visible identities and their one-based ordinals.
        let mut counts = Vec::new();
        let mut identities = Vec::with_capacity(visible.len());
        let query = self.features.system_ui.switcher_query_key();
        let filter = LiveFilter::parse(&query);
        let grouped = self.switcher_grouped();
        if grouped {
            // A collapsed page has one slot per application. Visit the full
            // snapshot once and only validate members of visible groups.
            let page = rows.get(visible)?;
            let frozen = self.features.switcher_groups.as_ref()?;
            let mut slots = HashMap::with_capacity(page.len());
            for (slot, row) in page.iter().enumerate() {
                if let RowData::WindowSwitcher { client_key, .. } = row.data
                    && let Some(app) = frozen.get(&client_key)
                {
                    slots.insert(app.as_str(), slot);
                }
            }
            counts.resize(page.len(), 0);
            identities.resize(page.len(), None);
            if !slots.is_empty() {
                // A narrow page or a single search result needs only one
                // comparison per candidate, avoiding a second string hash.
                let only = slots.iter().next().filter(|_| slots.len() == 1);
                self.visit_switcher_members(
                    &filter,
                    |app| match only {
                        Some((&name, &slot)) => (app == name).then_some(slot),
                        None => slots.get(app).copied(),
                    },
                    |slot, key, row| {
                        counts[slot] += 1;
                        // Never substitute a live sibling for a stale representative.
                        if row.data == page[slot].data {
                            identities[slot] = Some((key, slot, counts[slot]));
                        }
                    },
                );
            }
        } else {
            let mut groups = HashMap::new();
            for (index, row) in rows.iter().enumerate() {
                let identity =
                    self.live_switcher_application(&row.data, &filter)
                        .map(|(key, app)| {
                            let group = *groups.entry(app).or_insert_with(|| {
                                counts.push(0);
                                counts.len() - 1
                            });
                            counts[group] += 1;
                            (key, group, counts[group])
                        });
                if visible.contains(&index) {
                    identities.push(identity);
                }
            }
        }
        let mut cards = Vec::with_capacity(identities.len());
        for identity in identities {
            let card = match identity {
                Some((key, group, ordinal)) => {
                    let client = &self.state.clients[key];
                    let application = card_application_label(&client.class, &client.instance);
                    let title = card_title(&client.name);
                    SwitcherCard {
                        window: Some(client.win),
                        title: if title.is_empty() {
                            application.clone()
                        } else {
                            title
                        },
                        application,
                        other_screen: client
                            .mon
                            .filter(|&mon| Some(mon) != self.state.sel_mon)
                            .map(|mon| self.state.monitors[mon].num),
                        minimized: client.state.is_hidden,
                        ordinal,
                        count: counts[group],
                        cycle_group: (cycle_shortcut && counts[group] > 1).then_some(group),
                    }
                }
                None => SwitcherCard {
                    window: None,
                    title: "Unavailable window".into(),
                    application: String::new(),
                    other_screen: None,
                    minimized: false,
                    ordinal: 1,
                    count: 1,
                    cycle_group: None,
                },
            };
            cards.push(card);
        }
        let held = self.features.window_switcher_mods;
        let search_total = self.features.system_ui.switcher_search_total();
        let clear_shortcut = search_total.is_some()
            && !held.contains(Mods::CONTROL)
            && crate::jwm::input_handler::switcher_binding_step(
                &self.key_bindings,
                keys::KEY_u,
                held | Mods::CONTROL,
            )
            .is_none();
        let isolated = self.features.switcher_app.as_ref();
        let app_filter = !application_only
            && self.features.snap_assist.is_none()
            && (isolated.is_some()
                || self
                    .features
                    .system_ui
                    .selected_switcher_target()
                    .is_some_and(|(id, _)| {
                        cards.iter().any(|card| {
                            !card.application.is_empty()
                                && card.window.is_some_and(|window| window.raw() == id)
                        })
                    }));
        Some(SwitcherCards {
            workspace: None,
            app_filter,
            isolated_app: isolated.map(|app| app.label.clone()),
            app_shortcut: app_filter && self.switcher_app_shortcut(held),
            grouped,
            group_shortcut: self.switcher_group_shortcut(held),
            cards,
            search_total,
            clear_shortcut,
            application_only,
            release: release_label(held).into(),
        })
    }

    /// A title or app identity can change between the last edit and release.
    /// Recheck just the chosen card before focus, restore or middle-click.
    /// Filtering the opening snapshot must still be able to see every row.
    pub(crate) fn switcher_action_target(&self, window: u64, key: ClientKey) -> Option<ClientKey> {
        let query = self.features.system_ui.switcher_query_key();
        self.matching_switcher_client(window, key, &LiveFilter::parse(&query))
    }

    fn matching_switcher_client(
        &self,
        window: u64,
        key: ClientKey,
        filter: &LiveFilter<'_>,
    ) -> Option<ClientKey> {
        let key = self.live_switcher_client(window, key)?;
        filter
            .matches_client(self, key, &self.state.clients[key])
            .then_some(key)
    }

    /// Focus, close and touchpad preview all act on a frozen row. The same
    /// client can move off-tag or onto a locked head while the gesture is
    /// open, so validate its current eligibility as well as its identity.
    pub(crate) fn live_switcher_client(&self, window: u64, key: ClientKey) -> Option<ClientKey> {
        if let Some(plan) = self.features.snap_assist
            && !self.snap_assist_candidate(&plan, key)
        {
            return None;
        }
        let window = crate::backend::common_define::WindowId::from_raw(window);
        let client = self.state.clients.get(key)?;
        if client.win != window || self.wintoclient(window) != Some(key) {
            return None;
        }
        if self.features.switcher_app.is_some() || self.features.switcher_groups.is_some() {
            let identity = card_application(&client.class, &client.instance, window.raw());
            if self
                .features
                .switcher_app
                .as_ref()
                .is_some_and(|app| app.identity != identity)
                || self
                    .features
                    .switcher_groups
                    .as_ref()
                    .is_some_and(|groups| groups.get(&key) != Some(&identity))
            {
                return None;
            }
        }
        let monitor = self.state.monitors.get(client.mon?)?;
        (!self.monitor_is_locked(monitor.num)
            && switcher_eligible(&client.state, monitor.get_active_tags()))
        .then_some(key)
    }

    /// Start from the same eligible set as Alt+Tab. The focused window
    /// must itself appear in that snapshot. A missing WM_CLASS/app_id
    /// never turns all anonymous windows into a single application.
    pub(crate) fn application_switcher_snapshot(&self) -> Vec<SwitcherEntry> {
        let Some(focused) = self.get_selected_client_key() else {
            return Vec::new();
        };
        let mut entries = self.window_switcher_snapshot();
        let Some(index) = entries.iter().position(|entry| entry.client_key == focused) else {
            return Vec::new();
        };
        let origin = entries.remove(index);
        let app = card_application(&origin.class, &origin.instance, origin.window);
        entries
            .retain(|entry| card_application(&entry.class, &entry.instance, entry.window) == app);
        // A single-window app has nowhere to switch. Avoid taking grabs
        // and leave the user's focus and MRU order exactly as they were.
        if !entries.is_empty() {
            entries.insert(0, origin);
        }
        entries
    }

    /// The most-recently-used windows, selected monitor first — the same
    /// ordering the launcher's window list uses, minus only the windows the
    /// switcher cannot jump to (docks, swallowed, or on an inactive tag).
    /// Minimized windows keep their MRU place and are restored on commit.
    pub(crate) fn window_switcher_snapshot(&self) -> Vec<SwitcherEntry> {
        let mut ordered: Vec<MonitorKey> = Vec::new();
        // The monitor in front of the user first, so its windows rank ahead
        // of the ones on the other screen.
        ordered.extend(self.state.sel_mon);
        ordered.extend(
            self.state
                .monitor_order
                .iter()
                .copied()
                .filter(|key| Some(*key) != self.state.sel_mon),
        );

        let mut entries = Vec::new();
        for monitor_key in ordered {
            let Some(monitor) = self.state.monitors.get(monitor_key) else {
                continue;
            };
            // A locked monitor's windows sit behind an opaque shade and
            // cannot be focused, so a row for one would be a row that does
            // nothing — after printing its title on a screen that is not
            // locked. They come back with the shade.
            if self.monitor_is_locked(monitor.num) {
                continue;
            }
            let active_tags = monitor.get_active_tags();
            let Some(stack) = self.state.monitor_stack.get(monitor_key) else {
                continue;
            };
            for &client_key in stack {
                let Some(client) = self.state.clients.get(client_key) else {
                    continue;
                };
                if client.mon != Some(monitor_key) || !switcher_eligible(&client.state, active_tags)
                {
                    continue;
                }
                entries.push(SwitcherEntry {
                    window: client.win.raw(),
                    client_key,
                    title: client.name.clone(),
                    class: client.class.clone(),
                    instance: client.instance.clone(),
                    monitor: monitor.num,
                    on_selected_monitor: Some(monitor_key) == self.state.sel_mon,
                    minimized: client.state.is_hidden,
                });
            }
        }
        entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::{HitTarget, SystemUiHitTarget};
    use crate::backend::scroll::{PointerScroll, ScrollPhase, ScrollSource};
    use crate::jwm::features::system_ui::{ListKind, ListRow, RowData, SystemUiState};

    fn entry(window: u64, title: &str, class: &str) -> SwitcherEntry {
        SwitcherEntry {
            window,
            client_key: ClientKey::default(),
            title: title.to_string(),
            class: class.to_string(),
            instance: String::new(),
            monitor: 0,
            on_selected_monitor: true,
            minimized: false,
        }
    }

    fn switcher_panel(count: u64, selected: usize) -> SystemUiState {
        let rows = (0..count)
            .map(|n| ListRow {
                key: n.to_string(),
                text: format!("window {n}"),
                data: RowData::WindowSwitcher {
                    window: n,
                    client_key: ClientKey::default(),
                },
            })
            .collect();
        SystemUiState::window_switcher(rows, selected)
    }

    fn selected_window(panel: &SystemUiState) -> Option<u64> {
        panel.selected_switcher_window()
    }

    #[test]
    fn eligibility_excludes_swallowed_and_off_tag_windows() {
        let mut state = ClientState {
            tags: 1,
            ..Default::default()
        };
        assert!(switcher_eligible(&state, 1));
        state.is_hidden = true;
        assert!(switcher_eligible(&state, 1), "minimized but restorable");
        assert!(!switcher_eligible(&state, 2));
        state.tags = 0;
        assert!(!switcher_eligible(&state, 1), "parked scratchpad");
        state.is_sticky = true;
        assert!(switcher_eligible(&state, 1));
        state.is_swallowed = true;
        assert!(!switcher_eligible(&state, 1));
        state.is_swallowed = false;
        state.is_dock = true;
        state.tags = u32::MAX;
        assert!(!switcher_eligible(&state, 1));
        state.is_sticky = false;
        assert!(!switcher_eligible(&state, 1));
    }

    #[test]
    fn initial_selection_points_one_back_or_at_the_oldest() {
        assert_eq!(initial_selection(0, 1, true), None);
        assert_eq!(initial_selection(3, 0, true), None);
        assert_eq!(initial_selection(1, 1, true), Some(0));
        assert_eq!(initial_selection(3, 1, true), Some(1));
        assert_eq!(initial_selection(3, -1, true), Some(2));
        assert_eq!(initial_selection(1, -1, true), Some(0));
    }

    #[test]
    fn initial_selection_starts_at_the_head_when_nothing_is_focused() {
        // The selected monitor's tag is empty, or everything on it is
        // minimized: the head of the list is already the previous window,
        // so one tap must land on it rather than skip it.
        assert_eq!(initial_selection(3, 1, false), Some(0));
        assert_eq!(initial_selection(1, 1, false), Some(0));
        // Backward still opens on the oldest.
        assert_eq!(initial_selection(3, -1, false), Some(2));
        assert_eq!(initial_selection(0, 1, false), None);
    }

    #[test]
    fn the_wheel_browses_the_panel_and_only_a_click_can_end_the_gesture() {
        // The panel took a button grab so a click on a row can commit it;
        // on X11 that same grab delivers the wheel as buttons 4-7. Losing an
        // Alt+Tab to a touchpad flick is the regression this pins.
        assert_eq!(switcher_press(1), SwitcherPress::PickRow);
        assert_eq!(switcher_press(2), SwitcherPress::CloseRow);
        assert_eq!(switcher_press(4), SwitcherPress::Browse(-1));
        assert_eq!(switcher_press(5), SwitcherPress::Browse(1));
        assert_eq!(switcher_press(6), SwitcherPress::Browse(-1));
        assert_eq!(switcher_press(7), SwitcherPress::Browse(1));
        // A real click that is not pick or close still ends it.
        for button in [3u8, 8, 9] {
            assert_eq!(
                switcher_press(button),
                SwitcherPress::Cancel,
                "button {button} is a click"
            );
        }
    }

    #[test]
    fn a_release_commits_by_keysym_or_failing_that_by_the_live_mask() {
        let held = Mods::SUPER;
        let never = || -> Option<Mods> { panic!("an unrelated release must not query the mask") };
        // A known gesture modifier uses the post-release mask when available.
        assert!(release_commits(held, keys::KEY_Super_L, || Some(
            Mods::empty()
        )));
        assert!(release_commits(held, keys::KEY_Super_L, || None));
        assert!(!release_commits(held, keys::KEY_Alt_L, never));
        // A non-modifier key never commits and never costs a query.
        assert!(!release_commits(held, keys::KEY_Tab, never));
        assert!(!release_commits(held, keys::KEY_j, never));
        // altwin:meta_win — the Win key's keysym is Meta_L. Layout-neutral
        // evidence decides: Super is no longer down, so it commits...
        assert!(release_commits(held, keys::KEY_Meta_L, || Some(
            Mods::empty()
        )));
        assert!(release_commits(held, keys::KEY_Hyper_R, || Some(Mods::ALT)));
        // ...and while Super is still down it does not.
        assert!(!release_commits(held, keys::KEY_Meta_L, || Some(
            Mods::SUPER
        )));
        // Ctrl+Alt+Tab: letting go of either held modifier commits, as the
        // keysym path already promises.
        let both = Mods::ALT | Mods::CONTROL;
        assert!(release_commits(both, keys::KEY_Meta_R, || Some(
            Mods::CONTROL
        )));
        assert!(!release_commits(both, keys::KEY_Meta_R, || Some(both)));
        // No answer from the server is no commit; nothing held is no commit.
        assert!(!release_commits(held, keys::KEY_Meta_L, || None));
        assert!(!release_commits(Mods::empty(), keys::KEY_Super_L, never));
    }

    #[test]
    fn switcher_hint_names_the_commit_modifier_even_on_reverse_chords() {
        for (held, label) in [
            (Mods::ALT, "Release Alt"),
            (Mods::SUPER | Mods::SHIFT, "Release Super"),
            (Mods::CONTROL, "Release Ctrl"),
            (Mods::CONTROL | Mods::ALT, "Release a modifier"),
            (Mods::empty(), "Enter"),
        ] {
            for grouped in [false, true] {
                let hint = keyboard_hint(held, grouped);
                assert!(hint.contains(label));
                assert!(hint.contains("1–9"));
                assert_eq!(hint.contains("Del"), !grouped);
            }
        }
    }

    #[test]
    fn releasing_one_of_two_physical_modifier_keys_keeps_the_switcher_open() {
        let alt = Mods::ALT;
        assert!(!release_commits(alt, keys::KEY_Alt_L, || Some(alt)));
        assert!(release_commits(
            alt,
            keys::KEY_Alt_R,
            || Some(Mods::empty())
        ));

        // Distinct gesture modifiers are not interchangeable. Releasing
        // Control still commits when Alt remains held.
        let chord = Mods::ALT | Mods::CONTROL;
        assert!(release_commits(chord, keys::KEY_Control_L, || Some(alt)));
    }

    #[test]
    fn switcher_numbering_stays_on_the_visible_page_until_browsing_resumes() {
        let mut panel = switcher_panel(20, 19);
        assert_eq!(panel.visible_row_target(0), Some(8));
        assert!(panel.select_switcher_row(0));
        assert_eq!(selected_window(&panel), Some(8));
        assert!(!panel.select_switcher_row(0));
        assert_eq!(panel.visible_row_target(0), Some(8));
        assert!(panel.select_switcher_row(8));
        assert_eq!(selected_window(&panel), Some(16));
        assert_eq!(panel.remove_selected_switcher_row(), Some((16, false)));
        assert_eq!(selected_window(&panel), Some(17));
        assert!(panel.select_switcher_row(0));
        assert_eq!(selected_window(&panel), Some(7));
        panel.move_selection(-1);
        assert_eq!(selected_window(&panel), Some(6));
        assert_eq!(panel.visible_row_target(0), Some(0));
    }

    #[test]
    fn switcher_numbering_skips_the_clipped_row_and_preserves_partial_scroll() {
        let mut panel = switcher_panel(20, 0);
        assert_eq!(panel.scroll_list(2.25), Some(true));
        assert!(panel.select_switcher_row(0));
        assert_eq!(selected_window(&panel), Some(3));
        assert!(panel.select_switcher_row(8));
        assert!(!panel.select_switcher_row(9));
        assert_eq!(selected_window(&panel), Some(11));
        assert_eq!(panel.pointer_scroll_fraction(), 0.25);
    }

    #[test]
    fn same_app_numbering_ignores_missing_rows() {
        let SystemUiState::ListPanel { rows, .. } = switcher_panel(3, 1) else {
            unreachable!()
        };
        let mut panel =
            SystemUiState::switcher_with_icons(ListKind::ApplicationSwitcher, rows, Vec::new(), 1);
        assert!(panel.select_switcher_row(2));
        assert!(!panel.select_switcher_row(3));
        assert_eq!(selected_window(&panel), Some(2));
    }

    #[test]
    fn selection_steps_wrap_around_both_ends() {
        let mut panel = switcher_panel(3, 1);
        panel.move_selection(1);
        assert_eq!(selected_window(&panel), Some(2));
        // Past the tail comes back to the head.
        panel.move_selection(1);
        assert_eq!(selected_window(&panel), Some(0));
        // Past the head goes to the tail.
        panel.move_selection(-1);
        assert_eq!(selected_window(&panel), Some(2));
    }

    #[test]
    fn native_scroll_moves_the_switcher_target_instead_of_scrolling_past_it() {
        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let target = HitTarget::Background { output: None };
        for count in [3, 40] {
            jwm.features.system_ui = switcher_panel(count, 0);
            let left = PointerScroll {
                device: "wheel".into(),
                source: ScrollSource::Wheel,
                v120: Some((-120.0, 0.0)),
                ..Default::default()
            };
            backend.hit = SystemUiHitTarget::Outside;
            jwm.on_pointer_scroll(&mut backend, target, 0, 0.0, 0.0, left.clone());
            assert_eq!(selected_window(&jwm.features.system_ui), Some(0));
            backend.hit = SystemUiHitTarget::Item(0, 0.0);
            jwm.on_pointer_scroll(&mut backend, target, 0, 0.0, 0.0, left);
            assert_eq!(selected_window(&jwm.features.system_ui), Some(count - 1));

            // The stationary pointer retains the captured control while a
            // repaint invalidates the hit map. The tail cannot step again.
            let item = SystemUiHitTarget::Item(0, 0.0);
            let repaint = SystemUiHitTarget::Unavailable;
            for (phase, dy, hit, x, expected) in [
                (ScrollPhase::Started, 5.0, item, 0.0, count - 1),
                (ScrollPhase::Moved, 35.0, repaint, 0.0, 0),
                (ScrollPhase::Ended, 50.0, item, 0.0, 0),
                // Moving during a repaint requires a new valid hit. Even
                // returning to the original row cannot rearm the gesture.
                (ScrollPhase::Started, 5.0, item, 0.0, 0),
                (ScrollPhase::Moved, 35.0, repaint, 12.0, 0),
                (ScrollPhase::Ended, 50.0, item, 0.0, 0),
            ] {
                backend.hit = hit;
                let packet = PointerScroll {
                    device: "pad".into(),
                    delta: (0.0, dy),
                    phase,
                    ..Default::default()
                };
                jwm.on_pointer_scroll(&mut backend, target, 0, x, 0.0, packet);
                assert_eq!(selected_window(&jwm.features.system_ui), Some(expected));
            }
        }
    }

    #[test]
    fn selection_stays_put_on_a_single_or_empty_list() {
        let mut single = switcher_panel(1, 0);
        single.move_selection(1);
        assert_eq!(selected_window(&single), Some(0));
        single.move_selection(-1);
        assert_eq!(selected_window(&single), Some(0));

        let mut empty = switcher_panel(0, 0);
        empty.move_selection(1);
        assert_eq!(selected_window(&empty), None);
    }

    #[test]
    fn removing_a_row_slides_the_next_oldest_window_under_the_highlight() {
        // The highlight keeps its index, so the row after the closed one —
        // the next-oldest window — is where a commit now lands.
        let mut panel = switcher_panel(3, 1);
        assert_eq!(panel.remove_selected_switcher_row(), Some((1, false)));
        assert_eq!(selected_window(&panel), Some(2));

        let mut panel = switcher_panel(3, 0);
        assert_eq!(panel.remove_selected_switcher_row(), Some((0, false)));
        assert_eq!(selected_window(&panel), Some(1));

        // The survivors keep their MRU-snapshot order: nothing re-sorts
        // mid-gesture, whatever the close goes on to focus.
        let SystemUiState::ListPanel { rows, .. } = &panel else {
            panic!("the switcher is a list panel");
        };
        let order: Vec<u64> = rows
            .iter()
            .map(|row| match &row.data {
                RowData::WindowSwitcher { window, .. } => *window,
                _ => panic!("switcher rows carry windows"),
            })
            .collect();
        assert_eq!(order, [1, 2]);
    }

    #[test]
    fn removing_the_tail_row_clamps_the_highlight_onto_the_new_tail() {
        let mut panel = switcher_panel(3, 2);
        assert_eq!(panel.remove_selected_switcher_row(), Some((2, false)));
        assert_eq!(selected_window(&panel), Some(1));
    }

    #[test]
    fn removing_the_only_row_reports_the_gesture_empty() {
        let mut panel = switcher_panel(1, 0);
        assert_eq!(panel.remove_selected_switcher_row(), Some((0, true)));
        assert_eq!(selected_window(&panel), None);
        // Until the caller closes the panel it still steps without panicking
        // and without inventing a selection.
        panel.move_selection(1);
        assert_eq!(selected_window(&panel), None);
    }

    #[test]
    fn only_the_switcher_loses_a_row_to_a_close() {
        let mut inactive = SystemUiState::default();
        assert_eq!(inactive.remove_selected_switcher_row(), None);

        let mut notifications = SystemUiState::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: ListKind::Notifications(Default::default()),
            rows: vec![ListRow {
                key: "1".to_string(),
                text: "notification".to_string(),
                data: RowData::Notification {
                    id: 1,
                    sender: None,
                    actions: Vec::new(),
                    cursor: 0,
                },
            }],
            row_icons: Vec::new(),
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            selected: 0,
            message: String::new(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: "No notifications".to_string(),
        };
        assert_eq!(notifications.remove_selected_switcher_row(), None);
        assert!(
            matches!(&notifications, SystemUiState::ListPanel { rows, .. } if rows.len() == 1),
            "another panel's rows are untouched"
        );
    }

    #[test]
    fn switcher_row_shows_title_then_class_only_when_it_adds_something() {
        let row = switcher_row(&entry(7, "Firefox", "firefox"));
        assert!(row.contains("Firefox"));
        assert!(
            !row.contains('\u{2014}'),
            "redundant class stays off: {row}"
        );

        let row = switcher_row(&entry(7, "Document.pdf", "Evince"));
        assert!(row.contains("Document.pdf"));
        assert!(row.contains("Evince"), "distinct class is shown: {row}");
        assert!(
            row.contains('\u{2014}'),
            "distinct class joins with a dash: {row}"
        );

        // A window without a title falls back to its class.
        let row = switcher_row(&entry(7, "", "xterm"));
        assert!(row.contains("xterm"));
    }

    #[test]
    fn switcher_row_collapses_newlines_and_caps_long_titles() {
        let row = switcher_row(&entry(7, "line one\nline two", "app"));
        assert!(!row.contains('\n'), "one row is one line: {row:?}");

        let long = "x".repeat(400);
        let row = switcher_row(&entry(7, &long, "app"));
        assert!(row.contains('\u{2026}'), "long titles ellipsize: {row}");
        assert!(row.chars().count() < 100);
    }

    #[test]
    fn switcher_row_marks_windows_on_another_screen() {
        let mut other_head = entry(7, "Chat", "chat");
        other_head.on_selected_monitor = false;
        other_head.monitor = 1;
        let row = switcher_row(&other_head);
        assert!(row.contains("screen 1"), "{row}");
    }

    #[test]
    fn switcher_row_marks_a_minimized_window() {
        let mut minimized = entry(7, "Mail", "mail");
        minimized.minimized = true;
        let row = switcher_row(&minimized);
        assert!(row.contains("minimised"), "{row}");
    }

    #[test]
    fn commit_disposition_focuses_visible_restores_minimized_and_cancels_the_gone() {
        let state = |window: u64| match window {
            2 => Some(CommitWindowState::Visible),
            3 => Some(CommitWindowState::Minimized),
            _ => None,
        };
        assert_eq!(
            commit_disposition(Some(2), state),
            CommitDisposition::Focus(2)
        );
        assert_eq!(
            commit_disposition(Some(3), state),
            CommitDisposition::RestoreAndFocus(3)
        );
        // The window died — or moved off every active tag — mid-gesture.
        assert_eq!(
            commit_disposition(Some(9), state),
            CommitDisposition::Cancel
        );
        assert_eq!(commit_disposition(None, state), CommitDisposition::Cancel);
    }

    #[test]
    fn only_gesture_modifiers_resolve_to_a_commit_signal() {
        assert_eq!(modifier_of_keysym(keys::KEY_Alt_L), Some(Mods::ALT));
        assert_eq!(modifier_of_keysym(keys::KEY_Alt_R), Some(Mods::ALT));
        assert_eq!(modifier_of_keysym(keys::KEY_Super_L), Some(Mods::SUPER));
        assert_eq!(modifier_of_keysym(keys::KEY_Control_R), Some(Mods::CONTROL));
        // Tab walks the list; it never commits.
        assert_eq!(modifier_of_keysym(keys::KEY_Tab), None);
        // Shift is never armed: releasing it first must not end Alt+Shift+Tab.
        assert_eq!(modifier_of_keysym(keys::KEY_Shift_L), None);
        assert!(!release_commit_mods().contains(Mods::SHIFT));
    }

    /// Snapshot policy tests only need dummy ops and a configurable panel hit.
    struct SnapshotBackend {
        hit: SystemUiHitTarget,
        direct_focus: bool,
        window_ops: crate::backend::wayland_dummy_ops::DummyWindowOps,
        input_ops: crate::backend::wayland_dummy_ops::DummyInputOps,
        property_ops: crate::backend::wayland_dummy_ops::DummyPropertyOps,
        output_ops: crate::backend::wayland_dummy_ops::DummyOutputOps,
        key_ops: crate::backend::wayland_dummy_ops::DummyKeyOps,
        cursor_provider: crate::backend::wayland_dummy_ops::DummyCursorProvider,
        color_allocator: crate::backend::wayland_dummy_ops::DummyColorAllocator,
    }

    impl SnapshotBackend {
        fn new() -> Self {
            Self {
                hit: SystemUiHitTarget::Unavailable,
                direct_focus: false,
                window_ops: crate::backend::wayland_dummy_ops::DummyWindowOps,
                input_ops: crate::backend::wayland_dummy_ops::DummyInputOps,
                property_ops: crate::backend::wayland_dummy_ops::DummyPropertyOps,
                output_ops: crate::backend::wayland_dummy_ops::DummyOutputOps,
                key_ops: crate::backend::wayland_dummy_ops::DummyKeyOps,
                cursor_provider: crate::backend::wayland_dummy_ops::DummyCursorProvider,
                color_allocator: crate::backend::wayland_dummy_ops::DummyColorAllocator,
            }
        }
    }

    impl crate::backend::api::CompositorBenchmark for SnapshotBackend {}
    impl crate::backend::api::BackendDiagnostics for SnapshotBackend {}
    impl crate::backend::api::CompositorControl for SnapshotBackend {}
    impl crate::backend::api::CompositorMedia for SnapshotBackend {}
    impl crate::backend::api::CompositorWorkspaceEffects for SnapshotBackend {
        fn switcher_uses_direct_focus(&self) -> bool {
            self.direct_focus
        }

        fn compositor_system_ui_hit_test(&self, _x: f64, _y: f64) -> SystemUiHitTarget {
            self.hit
        }
    }
    impl crate::backend::api::CompositorWindowEffects for SnapshotBackend {}
    impl crate::backend::api::CompositorAnnotation for SnapshotBackend {}
    impl crate::backend::api::DisplayControl for SnapshotBackend {}
    impl crate::backend::api::RenderScheduler for SnapshotBackend {}

    impl crate::backend::api::Backend for SnapshotBackend {
        fn capabilities(&self) -> crate::backend::api::Capabilities {
            crate::backend::api::Capabilities::default()
        }

        fn root_window(&self) -> Option<crate::backend::common_define::WindowId> {
            Some(crate::backend::common_define::WindowId::from_raw(0))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn check_existing_wm(&self) -> Result<(), crate::backend::error::BackendError> {
            Ok(())
        }

        fn window_ops(&self) -> &dyn crate::backend::api::WindowOps {
            &self.window_ops
        }

        fn input_ops(&self) -> &dyn crate::backend::api::InputOps {
            &self.input_ops
        }

        fn property_ops(&self) -> &dyn crate::backend::api::PropertyOps {
            &self.property_ops
        }

        fn output_ops(&self) -> &dyn crate::backend::api::OutputOps {
            &self.output_ops
        }

        fn key_ops(&self) -> &dyn crate::backend::api::KeyOps {
            &self.key_ops
        }

        fn key_ops_mut(&mut self) -> &mut dyn crate::backend::api::KeyOps {
            &mut self.key_ops
        }

        fn cursor_provider(&mut self) -> &mut dyn crate::backend::api::CursorProvider {
            &mut self.cursor_provider
        }

        fn color_allocator(&mut self) -> &mut dyn crate::backend::api::ColorAllocator {
            &mut self.color_allocator
        }

        fn run(
            &mut self,
            _handler: &mut dyn crate::backend::api::EventHandler,
        ) -> Result<(), crate::backend::error::BackendError> {
            Ok(())
        }
    }

    #[test]
    fn application_switcher_respects_identity_visibility_and_peer_order() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;

        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let mut add = |raw, class: &str, instance: &str| {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor);
            client.class = class.into();
            client.instance = instance.into();
            client.name = "Same title".into();
            client.state.tags = jwm.state.monitors[monitor].get_active_tags();
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            key
        };
        let older = add(1, "Editor", "first");
        let other = add(2, "Browser", "Editor");
        let recent = add(3, "editor", "second");
        let origin = add(4, "Editor", "third");
        let classless = add(5, "", "third");
        let ids = |jwm: &Jwm| {
            jwm.application_switcher_snapshot()
                .into_iter()
                .map(|row| row.window)
                .collect::<Vec<_>>()
        };
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(None);
        assert!(ids(&jwm).is_empty());
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(origin));
        jwm.state.clients[older].state.is_hidden = true;
        assert_eq!(ids(&jwm), [4, 3, 1]);
        jwm.state.clients[recent].state.tags = 0;
        assert_eq!(ids(&jwm), [4, 1]);
        jwm.state.clients[older].state.is_swallowed = true;
        assert!(ids(&jwm).is_empty());
        jwm.state.clients[origin].class.clear();
        assert_eq!(ids(&jwm), [4, 5]);
        jwm.state.clients[origin].class = " unknown ".into();
        assert_eq!(ids(&jwm), [4, 5]);
        jwm.state.clients[classless].class = "Unknown".into();
        jwm.state.clients[origin].instance.clear();
        jwm.state.clients[classless].instance.clear();
        assert!(ids(&jwm).is_empty());
        jwm.state.clients[origin].class = jwm.state.clients[other].class.clone();
        jwm.state.clients[origin].state.tags = 0;
        assert!(ids(&jwm).is_empty(), "ineligible anchor");
    }

    #[test]
    fn direct_switcher_keeps_modal_guards_and_never_opens_an_invisible_panel() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::WMArgEnum;

        let mut backend = SnapshotBackend::new();
        backend.direct_focus = true;
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let [peer, other, origin] = [(1, "app"), (2, "other"), (3, "app")].map(|(raw, id)| {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor);
            client.class = id.into();
            client.state.tags = jwm.state.monitors[monitor].get_active_tags();
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            key
        });
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(origin));
        let next = WMArgEnum::Int(1);
        jwm.features.expose_active = true;
        assert!(jwm.application_switcher(&mut backend, &next).is_err());
        assert_eq!(jwm.get_selected_client_key(), Some(origin));
        jwm.features.expose_active = false;
        jwm.application_switcher(&mut backend, &next).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(peer));
        assert!(!jwm.features.system_ui.is_active());
        assert!(jwm.features.window_switcher_mods.is_empty());
        jwm.window_switcher(&mut backend, &WMArgEnum::Int(-1))
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(other));
        assert!(!jwm.features.system_ui.is_active());
    }

    fn card_panel(count: u64, selected: usize, capacity: usize) -> SystemUiState {
        let SystemUiState::ListPanel { rows, .. } = switcher_panel(count, selected) else {
            unreachable!()
        };
        SystemUiState::switcher_with_icons(
            ListKind::SwitcherCards {
                application_only: false,
                capacity,
                editing: false,
                decision: None,
            },
            rows,
            Vec::new(),
            selected,
        )
    }

    #[test]
    fn card_pages_pin_digits_to_the_visible_cards_and_resize_without_changing_selection() {
        let mut panel = card_panel(20, 19, 3);
        assert_eq!(panel.switcher_card_rows().unwrap().2, 17..20);
        assert!(panel.select_switcher_row(0));
        assert_eq!(selected_window(&panel), Some(17));
        assert_eq!(panel.switcher_card_rows().unwrap().2, 17..20);
        assert!(panel.select_switcher_row(2));
        assert_eq!(selected_window(&panel), Some(19));
        assert!(!panel.select_switcher_row(3));
        assert_eq!(panel.switcher_card_rows().unwrap().2, 17..20);
        panel.set_switcher_card_capacity(2);
        assert_eq!(selected_window(&panel), Some(19));
        assert_eq!(panel.switcher_card_rows().unwrap().2, 18..20);
        panel.page_selection(-1);
        assert_eq!(selected_window(&panel), Some(17));
        assert_eq!(panel.switcher_card_rows().unwrap().2, 16..18);
        assert!(panel.select_visible_row(0).is_some());
        assert_eq!(selected_window(&panel), Some(16));
        let SystemUiState::ListPanel { list_scroll, .. } = &mut panel else {
            unreachable!()
        };
        *list_scroll = Some(4.35);
        assert_eq!(panel.switcher_card_rows().unwrap().2, 4..6);
        assert_eq!(panel.pointer_scroll_fraction(), 0.);
        assert!(!panel.select_switcher_row(2));
        assert!(panel.select_switcher_row(0));
        assert_eq!(selected_window(&panel), Some(4));
    }

    #[test]
    fn grouped_page_badges_follow_live_search_and_cycle_without_replacing_stale_cards() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;

        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        for (index, class) in ["Browser", "Editor", "BROWSER", "editor", "Editor", "Viewer"]
            .into_iter()
            .enumerate()
        {
            let mut client = WMClient::new(WindowId::from_raw(100 + index as u64));
            client.mon = Some(monitor);
            client.class = class.into();
            client.name = "Report".into();
            client.state.tags = jwm.state.monitors[monitor].get_active_tags();
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
        }
        let mut entries = jwm.window_switcher_snapshot();
        entries.sort_by_key(|entry| entry.window);
        jwm.install_window_cards(&mut backend, &entries, false, 0);
        jwm.features.system_ui.set_switcher_card_capacity(2);
        if let SystemUiState::ListPanel { query, .. } = &mut jwm.features.system_ui {
            *query = "title:report".into();
        }
        assert!(jwm.toggle_switcher_groups());
        assert!(jwm.cycle_switcher_application(false));
        let badges = |jwm: &Jwm| {
            jwm.switcher_cards()
                .unwrap()
                .cards
                .into_iter()
                .map(|card| (card.window.map(|id| id.raw()), card.ordinal, card.count))
                .collect::<Vec<_>>()
        };
        assert_eq!(badges(&jwm), [(Some(102), 2, 2), (Some(101), 1, 3)]);

        // A sibling no longer matches, while the selected representative
        // changes class. Neither change should move the other card.
        jwm.state.clients[entries[3].client_key].name = "Draft".into();
        jwm.state.clients[entries[2].client_key].class = "Editor".into();
        assert_eq!(badges(&jwm), [(None, 1, 1), (Some(101), 1, 2)]);
        assert!(!jwm.cycle_switcher_application(false));
        assert!(jwm.features.system_ui.select_switcher_row(1));
        assert!(jwm.cycle_switcher_application(true));
        assert_eq!(badges(&jwm), [(None, 1, 1), (Some(104), 2, 2)]);
    }

    #[test]
    fn state_changes_retire_stale_switcher_badges_metadata_and_actions_together() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        for id in 100..103 {
            let mut client = WMClient::new(WindowId::from_raw(id));
            client.mon = Some(monitor);
            client.class = "Editor".into();
            client.name = "Report".into();
            client.state.tags = jwm.state.monitors[monitor].get_active_tags();
            client.state.is_urgent = true;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
        }
        let entries = jwm.window_switcher_snapshot();
        jwm.install_window_cards(&mut backend, &entries, false, 0);
        jwm.features.system_ui.set_switcher_card_capacity(3);
        if let SystemUiState::ListPanel { query, .. } = &mut jwm.features.system_ui {
            *query = "Is:Urgent".into();
        }
        jwm.rebuild_switcher_results();
        assert_eq!(jwm.switcher_cards().unwrap().cards[0].count, 3);
        let lost = &entries[1];
        jwm.state.clients[lost.client_key].state.is_urgent = false;
        jwm.refresh_switcher_metadata();
        let parts = jwm.features.system_ui.overlay_parts();
        assert_eq!(parts.items[1], "Unavailable window");
        assert!(parts.icons.is_none_or(|icons| icons[1].is_none()));
        let cards = jwm.switcher_cards().unwrap().cards;
        assert_eq!(cards[0].count, 2);
        assert!(cards[1].window.is_none());
        assert_eq!(cards[2].ordinal, 2);
        assert!(
            jwm.switcher_action_target(lost.window, lost.client_key)
                .is_none()
        );
        assert!(jwm.cycle_switcher_application(false));
        assert_eq!(
            jwm.features.system_ui.selected_switcher_window(),
            Some(entries[2].window)
        );
        // Forming a group while filtered must keep its excluded siblings
        // in the opening set so they can be found after clearing the query.
        assert!(jwm.toggle_switcher_groups());
        assert_eq!(jwm.switcher_cards().unwrap().cards[0].count, 2);
        if let SystemUiState::ListPanel { query, .. } = &mut jwm.features.system_ui {
            query.clear();
        }
        jwm.rebuild_switcher_results();
        assert_eq!(jwm.switcher_cards().unwrap().cards[0].count, 3);
    }

    #[test]
    fn frozen_card_projection_keeps_mru_groups_and_rejects_stale_instances() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let mut add = |raw, class: &str, instance: &str, title: &str| {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor);
            client.class = class.into();
            client.instance = instance.into();
            client.name = title.into();
            client.state.tags = jwm.state.monitors[monitor].get_active_tags();
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            key
        };
        let keys = [
            add(10, "Editor", "first", "One\n document"),
            add(11, "Browser", "second", "Browser"),
            add(12, "EDITOR", "third", "Another"),
            add(13, "unknown", "", "Unnamed A"),
            add(14, "", "", "Unnamed B"),
        ];
        let _late = add(15, "Editor", "late", "Late application");
        jwm.state.clients[keys[2]].state.is_hidden = true;
        let rows = keys
            .iter()
            .map(|&key| {
                let window = jwm.state.clients[key].win.raw();
                ListRow {
                    key: window.to_string(),
                    text: "frozen row".into(),
                    data: RowData::WindowSwitcher {
                        window,
                        client_key: key,
                    },
                }
            })
            .collect();
        jwm.features.system_ui = SystemUiState::switcher_with_icons(
            ListKind::SwitcherCards {
                application_only: false,
                capacity: 5,
                editing: false,
                decision: None,
            },
            rows,
            Vec::new(),
            0,
        );
        jwm.features.window_switcher_mods = Mods::SUPER;
        let payload = jwm.switcher_cards().unwrap();
        assert_eq!(payload.release, "Super");
        assert!(!payload.application_only);
        assert_eq!(
            payload
                .cards
                .iter()
                .map(|card| card.window.unwrap().raw())
                .collect::<Vec<_>>(),
            [10, 11, 12, 13, 14]
        );
        assert_eq!(payload.cards[0].title, "One document");
        assert_eq!((payload.cards[0].ordinal, payload.cards[0].count), (1, 2));
        assert_eq!((payload.cards[2].ordinal, payload.cards[2].count), (2, 2));
        assert!(payload.cards[2].minimized);
        assert_eq!(payload.cards[3].count, 1);
        assert_eq!(payload.cards[4].count, 1);
        jwm.state.clients.remove(keys[0]);
        let mut replacement = WMClient::new(WindowId::from_raw(10));
        replacement.mon = Some(monitor);
        replacement.name = "New private window".into();
        replacement.state.tags = jwm.state.monitors[monitor].get_active_tags();
        let replacement = jwm.insert_client(replacement);
        jwm.attach_to_monitor(replacement, monitor);
        jwm.refresh_switcher_metadata();
        let parts = jwm.features.system_ui.overlay_parts();
        assert_eq!(parts.items[0], "Unavailable window");
        assert!(parts.icons.as_ref().is_none_or(|icons| icons[0].is_none()));
        let next = jwm.switcher_cards().unwrap();
        assert_eq!(next.cards[0].window, None);
        assert_eq!(next.cards[0].title, "Unavailable window");
        assert!(next.cards[0].application.is_empty());
        assert_eq!(next.cards[0].cycle_group, None);
        assert!(!jwm.cycle_switcher_application(false));
        assert_eq!(jwm.features.system_ui.selected_switcher_window(), Some(10));
        assert_eq!((next.cards[2].ordinal, next.cards[2].count), (1, 1));
        assert_eq!(next.cards.len(), 5);
        // Retag events invalidate every metadata path even without external
        // IPC subscribers. The next flush retains the frozen position only.
        jwm.system_ui_dirty = false;
        jwm.state.clients[keys[2]].state.tags = 0;
        jwm.refresh_launcher_window_location(keys[2]);
        assert!(jwm.system_ui_dirty);
        jwm.refresh_switcher_metadata();
        let parts = jwm.features.system_ui.overlay_parts();
        assert_eq!(parts.items[2], "Unavailable window");
        assert!(parts.icons.as_ref().is_none_or(|icons| icons[2].is_none()));
        assert_eq!(jwm.switcher_cards().unwrap().cards[2].window, None);
    }

    #[test]
    fn switcher_app_press_keeps_ownership_until_mouse_release() {
        use crate::backend::api::SystemUiButton;
        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.system_ui = card_panel(3, 1, 3);
        backend.hit = SystemUiHitTarget::SwitcherApp;
        assert!(jwm.switcher_pointer_decision(&mut backend, 1));
        assert_eq!(
            jwm.features.system_ui_button_down,
            Some(SystemUiButton::SwitcherApp)
        );
        assert!(jwm.switcher_pointer_decision(&mut backend, 2));
        assert!(jwm.switcher_key_decision(&mut backend, 23, keys::KEY_Tab, false, false));
        let before = jwm.features.system_ui.selected_switcher_window();
        assert!(before.is_some());
        jwm.window_switcher(&mut backend, &crate::jwm::types::WMArgEnum::Int(1))
            .unwrap();
        assert_eq!(jwm.features.system_ui.selected_switcher_window(), before);
        assert!(jwm.cancel_switcher_app_press(&mut backend));
        assert!(jwm.features.system_ui_button_down.is_none());
        assert!(jwm.features.system_ui.is_window_switcher());
        assert!(jwm.release_switcher_pointer(&mut backend, 1));
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn switcher_group_press_owns_the_pointer_through_cancel() {
        use crate::backend::api::SystemUiButton;
        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.system_ui = card_panel(3, 1, 3);
        backend.hit = SystemUiHitTarget::SwitcherGroup;
        assert!(jwm.switcher_pointer_decision(&mut backend, 1));
        assert_eq!(
            jwm.features.system_ui_button_down,
            Some(SystemUiButton::SwitcherGroup)
        );
        assert!(jwm.switcher_pointer_decision(&mut backend, 4));
        assert!(jwm.switcher_key_decision(&mut backend, 23, keys::KEY_F3, false, false));
        assert!(jwm.switcher_key_decision(&mut backend, 23, keys::KEY_Escape, false, false));
        assert!(!jwm.switcher_header_held());
        assert!(jwm.release_switcher_pointer(&mut backend, 1));
        assert!(!jwm.features.system_ui.is_active());
        assert!(jwm.features.switcher_groups.is_none());
    }

    #[test]
    fn keyboard_card_decision_keeps_release_ownership_until_the_matching_code() {
        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.system_ui = card_panel(3, 1, 3);
        jwm.features
            .system_ui
            .set_switcher_decision(Some(SwitcherDecision::Key {
                keycode: 9,
                commit: false,
                restore_pair: false,
            }));
        assert!(jwm.switcher_key_decision(&mut backend, 9, keys::KEY_Escape, true, false));
        assert!(jwm.switcher_decision_release(&mut backend, 64));
        assert!(jwm.features.system_ui.is_window_switcher());
        assert!(jwm.switcher_decision_release(&mut backend, 9));
        assert!(!jwm.features.system_ui.is_active());
        assert!(!jwm.switcher_decision_release(&mut backend, 9));
        jwm.features.system_ui = card_panel(3, 1, 3);
        jwm.features
            .system_ui
            .set_switcher_decision(Some(SwitcherDecision::Key {
                keycode: 9,
                commit: false,
                restore_pair: false,
            }));
        assert!(!jwm.switcher_key_decision(&mut backend, 23, keys::KEY_Tab, false, false));
        assert_eq!(jwm.features.system_ui.switcher_decision(), None);
        assert!(!jwm.switcher_decision_release(&mut backend, 9));
        assert!(jwm.features.system_ui.is_window_switcher());
    }

    #[test]
    fn pointer_card_release_commits_only_its_original_live_target_and_can_cancel() {
        use crate::{backend::common_define::WindowId, core::models::WMClient};
        for cancel in [false, true] {
            let mut backend = SnapshotBackend::new();
            let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            let monitor = jwm.state.monitor_order[0];
            let mut client = WMClient::new(WindowId::from_raw(42));
            client.mon = Some(monitor);
            client.name = "Original window".into();
            client.state.tags = jwm.state.monitors[monitor].get_active_tags();
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            let rows = vec![ListRow {
                key: "42".into(),
                text: "Original window".into(),
                data: RowData::WindowSwitcher {
                    window: 42,
                    client_key: key,
                },
            }];
            jwm.features.system_ui = SystemUiState::switcher_with_icons(
                ListKind::SwitcherCards {
                    application_only: false,
                    capacity: 3,
                    editing: false,
                    decision: None,
                },
                rows,
                Vec::new(),
                0,
            );
            backend.hit = SystemUiHitTarget::Item(0, 0.);
            assert!(jwm.switcher_pointer_decision(&mut backend, 1));
            assert_eq!(
                jwm.features.system_ui.switcher_decision(),
                Some(SwitcherDecision::Pointer {
                    button: 1,
                    target: Some((42, key))
                })
            );
            assert!(jwm.switcher_decision_release(&mut backend, 64));
            assert!(jwm.features.system_ui.is_window_switcher());
            if cancel {
                assert!(jwm.switcher_key_decision(&mut backend, 9, keys::KEY_Escape, false, false));
                assert!(matches!(
                    jwm.features.system_ui.switcher_decision(),
                    Some(SwitcherDecision::Pointer { target: None, .. })
                ));
            }
            assert!(jwm.release_switcher_pointer(&mut backend, 1));
            assert!(!jwm.features.system_ui.is_active());
            if !cancel {
                assert_eq!(jwm.get_selected_client_key(), Some(key));
            }
        }
    }

    #[test]
    fn pointer_first_card_on_the_last_page_keeps_the_page_through_press_and_release() {
        use crate::{backend::common_define::WindowId, core::models::WMClient};
        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        jwm.state.monitors[monitor].geometry.m_w = 1280;
        jwm.state.monitors[monitor].geometry.m_h = 800;
        let capacity = crate::backend::compositor_common::switcher_cards::capacity(1280.);
        let mut keys = Vec::new();
        let mut rows = Vec::new();
        for index in 0..capacity + 4 {
            let window = (index + 1) as u64;
            let mut client = WMClient::new(WindowId::from_raw(window));
            client.mon = Some(monitor);
            client.state.tags = jwm.state.monitors[monitor].get_active_tags();
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            keys.push(key);
            rows.push(ListRow {
                key: window.to_string(),
                text: format!("Window {window}"),
                data: RowData::WindowSwitcher {
                    window,
                    client_key: key,
                },
            });
        }
        jwm.features.system_ui = SystemUiState::switcher_with_icons(
            ListKind::SwitcherCards {
                application_only: false,
                capacity,
                editing: false,
                decision: None,
            },
            rows,
            Vec::new(),
            capacity + 3,
        );
        assert_eq!(
            jwm.features.system_ui.switcher_card_rows().unwrap().2,
            4..capacity + 4
        );
        backend.hit = SystemUiHitTarget::Item(0, 0.);
        assert!(jwm.switcher_pointer_decision(&mut backend, 1));
        assert_eq!(
            jwm.features.system_ui.switcher_card_rows().unwrap().2,
            4..capacity + 4
        );
        assert_eq!(jwm.features.system_ui.selected_switcher_window(), Some(5));
        assert_eq!(
            jwm.features.system_ui.switcher_decision(),
            Some(SwitcherDecision::Pointer {
                button: 1,
                target: Some((5, keys[4]))
            })
        );
        assert!(jwm.release_switcher_pointer(&mut backend, 1));
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.get_selected_client_key(), Some(keys[4]));
    }

    #[test]
    fn switcher_search_keeps_filenames_beyond_the_title_limit() {
        for prefix in ["/", "~/"] {
            let path = format!("{prefix}{}/", "长目录/".repeat(90));
            let first = card_title(&format!("{path}报告 1.txt"));
            assert!(first.starts_with(prefix) && first.ends_with("报告 1.txt"));
            assert_eq!(first.chars().count(), 200);
            assert_ne!(first, card_title(&format!("{path}报告 2.txt")));
        }
        assert_eq!(card_title("/short/name.txt"), "/short/name.txt");
        assert!(card_title(&format!("Notes {}", "x".repeat(300))).starts_with("Notes "));
    }

    #[test]
    fn window_cards_keep_complete_graphemes_at_both_ends() {
        assert_eq!(card_label("Quick 👩🏽‍💻 note", 9), "Quick");
        assert_eq!(card_label("A 🇨🇳 🇧🇷", 6), "A 🇨🇳");
        assert_eq!(card_label("Ab\u{202e}c\u{2069}d", 5), "Abcd");
        let file = "x".repeat(197);
        let path = format!("/{}👩🏽‍💻{file}", "folder/".repeat(80));
        assert_eq!(card_title(&path), format!("/…{file}"));
    }

    #[test]
    fn card_labels_and_application_scope_are_bounded_and_unambiguous() {
        assert_eq!(card_label("  one\n two\tthree  ", 8), "one two");
        assert_eq!(card_label(&"é".repeat(300), 200).chars().count(), 200);
        assert_eq!(card_application_label("unknown", " UNKNOWN "), "");
        assert_eq!(card_application_label(" unknown ", "My\nApp"), "My App");
        assert_eq!(card_application_label("Editor", "MyApp"), "Editor");
        assert_eq!(
            card_application_label(&"文".repeat(120), "")
                .chars()
                .count(),
            80
        );
        assert_eq!(
            card_application(" editor ", "ignored", 1),
            card_application("EDITOR", "other", 2)
        );
        assert_ne!(
            card_application("", "Editor", 1),
            card_application("Editor", "", 2)
        );
        assert_ne!(
            card_application("unknown", "", 1),
            card_application("unknown", "", 2)
        );
        for (mods, label) in [
            (Mods::ALT, "Alt"),
            (Mods::SUPER, "Super"),
            (Mods::CONTROL, "Ctrl"),
            (Mods::empty(), "Enter"),
        ] {
            assert_eq!(release_label(mods), label);
        }
        let SystemUiState::ListPanel { rows, .. } = switcher_panel(3, 1) else {
            unreachable!()
        };
        let panel = SystemUiState::switcher_with_icons(
            ListKind::SwitcherCards {
                application_only: true,
                capacity: 2,
                editing: false,
                decision: None,
            },
            rows,
            Vec::new(),
            1,
        );
        assert!(panel.switcher_card_rows().unwrap().0);
        assert!(switcher_panel(3, 1).switcher_card_rows().is_none());
    }

    #[test]
    fn application_switcher_uses_the_same_selection_and_close_path() {
        let SystemUiState::ListPanel { rows, .. } = switcher_panel(3, 1) else {
            unreachable!()
        };
        let mut panel =
            SystemUiState::switcher_with_icons(ListKind::ApplicationSwitcher, rows, Vec::new(), 1);
        assert!(panel.is_window_switcher());
        assert_eq!(panel.panel_kind(), Some("window_switcher"));
        assert_eq!(selected_window(&panel), Some(1));
        assert_eq!(panel.remove_selected_switcher_row(), Some((1, false)));
        assert_eq!(selected_window(&panel), Some(2));
        panel.move_selection(1);
        assert_eq!(selected_window(&panel), Some(0));
    }

    #[test]
    fn frozen_rows_recheck_current_eligibility_before_close_preview_and_focus() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;

        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let mut other = jwm.createmon(true);
        other.num = 7;
        let other = jwm.insert_monitor(other);
        jwm.features.monitor_lock.lock(7, (1920, 0, 1920, 1080));

        let mut client = WMClient::new(WindowId::from_raw(0x5d05));
        client.mon = Some(monitor);
        client.state.tags = jwm.state.monitors[monitor].get_active_tags();
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        let row = jwm.window_switcher_snapshot().pop().unwrap();
        let resolve = |jwm: &Jwm| jwm.live_switcher_client(row.window, row.client_key);

        jwm.state.clients[key].state.is_hidden = true;
        assert_eq!(resolve(&jwm), Some(key), "minimized windows stay eligible");
        jwm.state.clients[key].state.tags = 0;
        assert_eq!(resolve(&jwm), None);
        jwm.state.clients[key].state.is_sticky = true;
        assert_eq!(resolve(&jwm), Some(key));
        jwm.state.clients[key].state.is_swallowed = true;
        assert_eq!(resolve(&jwm), None);
        jwm.state.clients[key].state.is_swallowed = false;
        jwm.state.clients[key].state.is_desktop = true;
        assert_eq!(resolve(&jwm), None);
        jwm.state.clients[key].state.is_desktop = false;
        jwm.state.clients[key].mon = Some(other);
        assert_eq!(resolve(&jwm), None, "now behind the other output's shade");
        assert!(
            jwm.window_switcher_snapshot().is_empty(),
            "stale stack entry"
        );
        jwm.features.monitor_lock.unlock(7);
        assert_eq!(resolve(&jwm), Some(key), "eligible again after unlock");
        jwm.state.clients[key].mon = None;
        assert_eq!(resolve(&jwm), None);
    }

    /// A managed external bar (polybar, tint2) carries every tag bit and sits
    /// at the MRU tail because it never takes focus — exactly where
    /// Alt+Shift+Tab opens. It must not get a row, or releasing Alt would
    /// make the panel the selected client.
    #[test]
    fn a_managed_dock_gets_no_row_even_though_it_is_on_every_tag() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;

        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let mut monitor = jwm.createmon(true);
        monitor.num = 7;
        let monitor = jwm.insert_monitor(monitor);
        jwm.state.sel_mon = Some(monitor);

        let dock_window = 0x5d0c_u64;
        // Attach order is reverse MRU: the dock mapped first, so it ends up
        // at the tail, behind the two terminals that took focus since.
        for (raw, dock) in [(dock_window, true), (0x5d01, false), (0x5d02, false)] {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor);
            client.name = format!("window-{raw:x}");
            if dock {
                // What updatewindowtype leaves on a non-transient DOCK.
                client.state.is_dock = true;
                client.state.is_floating = true;
                client.state.never_focus = true;
                client.state.tags = u32::MAX;
            } else {
                client.state.tags = 0b1;
            }
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
        }

        let entries: Vec<u64> = jwm
            .window_switcher_snapshot()
            .into_iter()
            .filter(|entry| entry.monitor == 7)
            .map(|entry| entry.window)
            .collect();
        assert_eq!(entries, vec![0x5d02, 0x5d01], "MRU order, no bar row");
        // The backward gesture opens on the oldest row: a real window now.
        let oldest = initial_selection(entries.len(), -1, true).map(|index| entries[index]);
        assert_eq!(oldest, Some(0x5d01));
        assert!(!entries.contains(&dock_window));
    }

    /// A desktop-type window (icon layer, wallpaper client) is shell chrome
    /// like a dock: it sits on every tag and never takes focus, so it gets
    /// no Alt+Tab row either.
    #[test]
    fn a_managed_desktop_window_gets_no_row() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;

        let mut backend = SnapshotBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let mut monitor = jwm.createmon(true);
        monitor.num = 8;
        let monitor = jwm.insert_monitor(monitor);
        jwm.state.sel_mon = Some(monitor);

        let desktop_window = 0x5e0d_u64;
        for (raw, desktop) in [(desktop_window, true), (0x5e01, false)] {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor);
            client.name = format!("window-{raw:x}");
            if desktop {
                // What updatewindowtype leaves on a non-transient DESKTOP.
                client.state.is_desktop = true;
                client.state.is_floating = true;
                client.state.never_focus = true;
                client.state.tags = u32::MAX;
            } else {
                client.state.tags = 0b1;
            }
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
        }

        let entries: Vec<u64> = jwm
            .window_switcher_snapshot()
            .into_iter()
            .filter(|entry| entry.monitor == 8)
            .map(|entry| entry.window)
            .collect();
        assert_eq!(entries, vec![0x5e01]);
    }
}
