//! Search editing and Escape through the ordinary modal key dispatcher.

use super::*;

#[test]
fn search_escape_leaves_the_hub_and_notifications_open_until_a_new_press() {
    use crate::jwm::features::{SystemUiState, system_ui::ControlCenterInputs};
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    let hub = SystemUiState::control_center(&ControlCenterInputs {
        shell_hub: true,
        ..Default::default()
    });
    let notices = SystemUiState::notification_center(&jwm.features.notifications, 1_000);
    let mut press = |jwm: &mut Jwm, key, mods, repeat| {
        dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, repeat);
    };
    for panel in [hub, notices] {
        jwm.features.system_ui = panel;
        press(&mut jwm, keys::KEY_f, Mods::CONTROL, false);
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
        for repeat in [false, true] {
            press(&mut jwm, keys::KEY_Escape, Mods::empty(), repeat);
            assert!(jwm.features.system_ui.is_active());
            assert_eq!(jwm.features.system_ui.search_query(), None);
        }
        press(&mut jwm, keys::KEY_Escape, Mods::empty(), false);
        assert!(!jwm.features.system_ui.is_active());
    }
}

#[test]
fn search_escape_keeps_marked_copies_after_cancelling_a_clear() {
    let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
    let originals = jwm.clipboard_json();
    let mut press = |jwm: &mut Jwm, key, mods, repeat| {
        dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, repeat);
    };
    for ch in "cd".chars() {
        press(&mut jwm, ch as u32, Mods::empty(), false);
    }
    press(&mut jwm, keys::KEY_a, Mods::CONTROL, false);
    let marked = jwm.features.system_ui.clipboard_marks().unwrap().revision();
    press(&mut jwm, keys::KEY_Delete, Mods::CONTROL, false);
    assert!(jwm.features.system_ui.clipboard_clear_pending());
    for repeat in [false, true] {
        press(&mut jwm, keys::KEY_Escape, Mods::empty(), repeat);
        assert!(!jwm.features.system_ui.clipboard_clear_pending());
        assert_eq!(jwm.features.system_ui.search_query(), Some("cd"));
        let selection = jwm.features.system_ui.clipboard_marks().unwrap();
        assert_eq!(selection.len(), 2);
        assert_eq!(selection.revision(), marked);
    }
    press(&mut jwm, keys::KEY_Escape, Mods::empty(), false);
    assert!(jwm.features.system_ui.clipboard_marks().is_none());
    assert_eq!(jwm.features.system_ui.search_query(), Some("cd"));
    assert_eq!(jwm.clipboard_json(), originals);
}

#[test]
fn sender_search_restores_selection_and_redo_without_sharing_its_own_edits() {
    for back in [keys::KEY_F4, keys::KEY_Escape] {
        for all in [false, true] {
            let (mut jwm, mut backend, input, id) = notification_copy_fixture();
            let mut press = |jwm: &mut Jwm, key, mods| {
                dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, false);
            };
            let ctrl = Mods::CONTROL;
            let plain = Mods::empty();
            press(&mut jwm, keys::KEY_f, ctrl);
            for ch in "build completed".chars() {
                press(&mut jwm, ch as u32, plain);
            }
            press(&mut jwm, keys::KEY_z, ctrl);
            assert_eq!(jwm.features.system_ui.search_query(), Some("build "));
            if all {
                press(&mut jwm, keys::KEY_a, ctrl);
            } else {
                press(&mut jwm, keys::KEY_Left, Mods::SHIFT);
            }
            press(&mut jwm, keys::KEY_F4, plain);
            press(&mut jwm, keys::KEY_y, ctrl);
            assert_eq!(jwm.features.system_ui.search_query(), Some(""));
            press(&mut jwm, keys::KEY_z, plain);
            jwm.features
                .system_ui
                .refresh_notification_center(&jwm.features.notifications, 2_000);
            press(&mut jwm, back, plain);
            assert_eq!(
                jwm.features.system_ui.selected_notification_cursor(),
                Some((id, 0))
            );
            assert_eq!(
                jwm.features.system_ui.selected_search_text(false),
                Some(if all { "build " } else { " " })
            );
            press(&mut jwm, keys::KEY_y, ctrl);
            assert_eq!(
                jwm.features.system_ui.search_query(),
                Some("build completed")
            );
            press(&mut jwm, keys::KEY_z, ctrl);
            press(&mut jwm, keys::KEY_x, plain);
            assert_eq!(
                jwm.features.system_ui.search_query(),
                Some(if all { "x" } else { "buildx" })
            );
        }
    }
}

#[test]
fn search_escape_keeps_the_restored_query_after_leaving_a_sender() {
    let (mut jwm, mut backend, input, id) = notification_copy_fixture();
    let mut press = |jwm: &mut Jwm, key, repeat| {
        dispatch_shell_test_key(jwm, &mut backend, &input, key, Mods::empty(), repeat);
    };
    press(&mut jwm, keys::KEY_slash, false);
    press(&mut jwm, keys::KEY_b, false);
    press(&mut jwm, keys::KEY_F4, false);
    assert_eq!(jwm.features.system_ui.notice_scope_app(), Some("Builder"));
    press(&mut jwm, keys::KEY_z, false);
    assert_eq!(jwm.features.system_ui.selected_notification(), None);
    for repeat in [false, true] {
        press(&mut jwm, keys::KEY_Escape, repeat);
        assert_eq!(jwm.features.system_ui.notice_scope_app(), None);
        assert_eq!(jwm.features.system_ui.search_query(), Some("b"));
        assert_eq!(
            jwm.features.system_ui.selected_notification_cursor(),
            Some((id, 0))
        );
    }
    press(&mut jwm, keys::KEY_z, false);
    assert_eq!(jwm.features.system_ui.search_query(), Some("bz"));
    assert_eq!(jwm.features.system_ui.selected_notification(), None);
}

#[test]
fn search_escape_holds_the_x11_grab_through_repeat_and_releases_by_code() {
    use std::sync::atomic::Ordering::Relaxed;
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    jwm.features.system_ui = repeat_test_launcher();
    input.release_needs_grab.store(true, Relaxed);
    input.select(keys::KEY_Escape);
    jwm.on_key_press(&mut backend, 9, 0, 1, false);
    jwm.on_key_release(&mut backend, 10, None, 2);
    assert_eq!(jwm.features.system_ui_escape, Some((9, "launcher")));
    input.key_still_down.store(true, Relaxed);
    jwm.on_key_release(&mut backend, 9, None, 3);
    jwm.on_key_press(&mut backend, 9, 0, 3, true);
    assert!(jwm.features.system_ui.is_launcher());
    assert_ne!(input.grabs.lock().unwrap().last(), Some(&false));
    // A mapping change cannot redirect the matching physical release.
    input.select(keys::KEY_a);
    input.key_still_down.store(false, Relaxed);
    jwm.on_key_release(&mut backend, 9, None, 4);
    assert!(!jwm.features.system_ui.is_active());
    assert_eq!(input.grabs.lock().unwrap().last(), Some(&false));
    jwm.features.system_ui = repeat_test_launcher();
    jwm.on_key_release(&mut backend, 9, None, 5);
    assert!(jwm.features.system_ui.is_launcher());
    // Wayland retains ownership of the closing edge at the seat.
    input.release_needs_grab.store(false, Relaxed);
    input.select(keys::KEY_Escape);
    jwm.on_key_press(&mut backend, 9, 0, 6, false);
    assert!(!jwm.features.system_ui.is_active());
}

#[test]
fn search_escape_can_recover_after_an_interruption_or_a_lost_release() {
    use std::sync::atomic::Ordering::Relaxed;
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    input.release_needs_grab.store(true, Relaxed);
    jwm.features.system_ui = repeat_test_launcher();
    input.select(keys::KEY_Escape);
    jwm.on_key_press(&mut backend, 9, 0, 1, false);
    input.select(keys::KEY_a);
    jwm.on_key_press(&mut backend, 38, 0, 2, false);
    input.select(keys::KEY_Escape);
    jwm.on_key_press(&mut backend, 9, 0, 3, true);
    jwm.on_key_release(&mut backend, 9, None, 4);
    assert_eq!(jwm.features.system_ui.search_query(), Some("a"));
    // No key-up arrives for the first press. A fresh Escape still works.
    jwm.on_key_press(&mut backend, 9, 0, 5, false);
    jwm.on_key_press(&mut backend, 9, 0, 6, false);
    jwm.on_key_release(&mut backend, 9, None, 7);
    assert!(!jwm.features.system_ui.is_active());
}

#[test]
fn held_escape_leaves_the_calendar_year_without_discarding_the_date_range() {
    use crate::jwm::features::SystemUiState;
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    input
        .release_needs_grab
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let date = chrono::NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
    for from_hub in [false, true] {
        jwm.features.system_ui = SystemUiState::calendar(date.and_hms_opt(12, 0, 0).unwrap());
        jwm.features.system_ui_return_to_hub = from_hub;
        for (key, mods) in [
            (keys::KEY_space, Mods::empty()),
            (keys::KEY_Right, Mods::SHIFT),
            (keys::KEY_y, Mods::empty()),
            (keys::KEY_Page_Down, Mods::empty()),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, false);
        }
        assert!(jwm.features.system_ui.calendar_overview().is_some());
        input.select(keys::KEY_Escape);
        jwm.on_key_press(&mut backend, 9, 0, 1, false);
        jwm.on_key_press(&mut backend, 9, 0, 2, true);
        jwm.on_key_release(&mut backend, 9, None, 3);
        assert!(jwm.features.system_ui.calendar_overview().is_none());
        assert_eq!(jwm.features.system_ui.calendar_anchor(), Some(date));
        assert_eq!(jwm.features.system_ui.selected_date(), date.succ_opt());
        assert_eq!(jwm.features.system_ui_return_to_hub, from_hub);
    }
}

#[test]
fn closing_the_month_hub_or_notifications_waits_for_the_x11_release() {
    use crate::jwm::features::{SystemUiState, system_ui::ControlCenterInputs};
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    input
        .release_needs_grab
        .store(true, std::sync::atomic::Ordering::Relaxed);
    input.select(keys::KEY_Escape);
    for panel in [
        SystemUiState::calendar(chrono::NaiveDateTime::default()),
        SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            ..Default::default()
        }),
        SystemUiState::notification_center(&jwm.features.notifications, 1_000),
    ] {
        let kind = panel.panel_kind();
        jwm.features.system_ui = panel;
        jwm.on_key_press(&mut backend, 9, 0, 1, false);
        jwm.on_key_press(&mut backend, 9, 0, 2, true);
        jwm.on_key_release(&mut backend, 10, None, 3);
        assert_eq!(jwm.features.system_ui.panel_kind(), kind);
        jwm.on_key_release(&mut backend, 9, None, 4);
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.features.system_ui_escape, None);
    }
}

#[test]
fn a_pending_escape_cannot_close_a_replacement_or_a_lock() {
    use crate::jwm::features::SystemUiState;
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    input
        .release_needs_grab
        .store(true, std::sync::atomic::Ordering::Relaxed);
    input.select(keys::KEY_Escape);
    for next in [
        SystemUiState::calendar(chrono::NaiveDateTime::default()),
        SystemUiState::lock(),
    ] {
        let kind = next.panel_kind();
        jwm.features.system_ui = repeat_test_launcher();
        jwm.on_key_press(&mut backend, 9, 0, 1, false);
        assert!(jwm.features.system_ui_escape.is_some());
        jwm.features.system_ui = next;
        jwm.on_key_release(&mut backend, 9, None, 2);
        assert_eq!(jwm.features.system_ui.panel_kind(), kind);
        assert_eq!(jwm.features.system_ui_escape, None);
    }
    jwm.features.system_ui = repeat_test_launcher();
    jwm.on_key_press(&mut backend, 9, 0, 3, false);
    jwm.close_system_ui(&mut backend);
    jwm.features.system_ui = repeat_test_launcher();
    jwm.on_key_release(&mut backend, 9, None, 4);
    assert!(jwm.features.system_ui.is_launcher());
}

#[test]
fn shifted_search_keeps_appearance_preview_on_shift_space() {
    use crate::jwm::features::SystemUiState;
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    let current = crate::config::CONFIG.load_full();
    jwm.features.system_ui = SystemUiState::appearance_picker(&current);
    jwm.features.system_ui.prefill_appearance_query("motion");
    input
        .second_level
        .store(keys::KEY_nobreakspace, std::sync::atomic::Ordering::Relaxed);
    // A repeat cannot start a preview or insert the alternate space.
    dispatch_shell_test_key(
        &mut jwm,
        &mut backend,
        &input,
        keys::KEY_space,
        Mods::SHIFT,
        true,
    );
    assert_eq!(jwm.features.system_ui.search_query(), Some("motion"));
}

#[test]
fn a_layout_slash_starts_the_hub_or_notification_search_before_becoming_text() {
    use crate::jwm::features::{SystemUiState, system_ui::ControlCenterInputs};
    use crate::jwm::types::WMKey;
    use std::sync::atomic::Ordering::Relaxed;
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    let hub = || {
        SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            ..Default::default()
        })
    };
    let notices = SystemUiState::notification_center(&jwm.features.notifications, 1_000);
    let mut press = |jwm: &mut Jwm, base, level, mods| {
        input.second_level.store(level, Relaxed);
        dispatch_shell_test_key(jwm, &mut backend, &input, base, mods, false);
    };
    let shift = Mods::SHIFT;
    for panel in [hub(), notices] {
        jwm.features.system_ui = panel;
        for (base, level) in [
            (keys::KEY_7, keys::KEY_ampersand),
            (keys::KEY_slash, keys::KEY_question),
            (keys::KEY_7, 0),
        ] {
            press(&mut jwm, base, level, shift);
            assert_eq!(jwm.features.system_ui.search_query(), None);
        }
        press(&mut jwm, keys::KEY_7, keys::KEY_slash, shift);
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
        press(&mut jwm, keys::KEY_7, keys::KEY_slash, shift);
        assert_eq!(jwm.features.system_ui.search_query(), Some("/"));
    }
    jwm.features.system_ui = hub();
    jwm.key_bindings = vec![WMKey::new(
        shift,
        keys::KEY_7,
        Some(Jwm::control_center),
        WMArgEnum::Int(0),
    )];
    press(&mut jwm, keys::KEY_7, keys::KEY_slash, shift);
    assert!(!jwm.features.system_ui.is_active());
}

#[test]
fn shifted_search_uses_the_current_layout_without_remapping_actions() {
    use crate::jwm::types::WMKey;
    use std::sync::atomic::Ordering;
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    jwm.features.system_ui = repeat_test_launcher();
    let mut press = |jwm: &mut Jwm, base, level, mods| {
        input.second_level.store(level, Ordering::Relaxed);
        dispatch_shell_test_key(jwm, &mut backend, &input, base, mods, false);
    };
    let shift = Mods::SHIFT;
    // US, German, British, French AZERTY and a custom Unicode mapping.
    for (base, level) in [
        (keys::KEY_7, keys::KEY_ampersand),
        (keys::KEY_7, keys::KEY_slash),
        (keys::KEY_3, keys::KEY_sterling),
        (keys::KEY_eacute, keys::KEY_2),
        (keys::KEY_a, 0x0100_4e2d),
        (keys::KEY_space, keys::KEY_space),
        // Missing or unprintable mappings keep the existing text fallback.
        (keys::KEY_2, 0),
        (keys::KEY_a, keys::KEY_F1),
    ] {
        press(&mut jwm, base, level, shift);
    }
    press(&mut jwm, keys::KEY_a, keys::KEY_A, shift | Mods::CAPS);
    press(&mut jwm, keys::KEY_a, keys::KEY_A, Mods::CAPS);
    press(
        &mut jwm,
        keys::KEY_KP_End,
        keys::KEY_KP_1,
        shift | Mods::NUMLOCK,
    );
    press(&mut jwm, keys::KEY_F1, keys::KEY_a, shift);
    assert_eq!(jwm.features.system_ui.search_query(), Some("&/£2中 @AAa"));
    jwm.key_bindings = vec![WMKey::new(
        shift,
        keys::KEY_7,
        Some(Jwm::app_launcher),
        WMArgEnum::Int(0),
    )];
    press(&mut jwm, keys::KEY_7, keys::KEY_slash, shift);
    assert!(!jwm.features.system_ui.is_active());
}

#[test]
fn panel_copy_keeps_the_original_selection_and_query_across_search_surfaces() {
    use crate::jwm::features::{
        SystemUiState, media_library::MediaKind, system_ui::ControlCenterInputs,
    };

    let mut hub = SystemUiState::control_center(&ControlCenterInputs {
        shell_hub: true,
        ..Default::default()
    });
    hub.begin_hub_search();
    let text = "a e\u{301}👩🏽‍💻";
    for panel in [
        hub,
        SystemUiState::info("Keys", vec!["Help".into()]),
        SystemUiState::appearance_picker(&crate::config::CONFIG.load()),
        SystemUiState::wallpaper_picker(&[], "", ""),
        SystemUiState::media_library(MediaKind::Music, None, false),
        SystemUiState::media_library(MediaKind::Video, None, false),
    ] {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.accept_clipboard_text = true;
        jwm.features.system_ui = panel;
        for ch in text.chars() {
            jwm.type_system_ui_character(ch);
        }
        jwm.sync_system_ui(&mut backend);
        let mut press = |backend: &mut ConfigureReplyBackend, key, mods, repeat| {
            dispatch_shell_test_key(&mut jwm, backend, &input, key, mods, repeat);
        };
        let ctrl = Mods::CONTROL;
        press(&mut backend, keys::KEY_c, ctrl, false);
        assert!(backend.clipboard_text_attempts.is_empty());
        assert!(
            !backend
                .system_ui_hint
                .as_deref()
                .unwrap()
                .contains("Ctrl+C copy")
        );
        for _ in 0..2 {
            press(&mut backend, keys::KEY_Left, Mods::SHIFT, false);
        }
        assert!(
            backend
                .system_ui_hint
                .as_deref()
                .unwrap()
                .contains("Ctrl+C copy selection")
        );
        press(&mut backend, keys::KEY_c, ctrl, false);
        press(&mut backend, keys::KEY_c, ctrl, true);
        press(&mut backend, keys::KEY_c, ctrl | Mods::SHIFT, false);
        assert_eq!(backend.clipboard_text_attempts, ["e\u{301}👩🏽‍💻"]);
        press(&mut backend, keys::KEY_a, ctrl, false);
        press(&mut backend, keys::KEY_c, ctrl, false);
        assert_eq!(backend.clipboard_text_attempts, ["e\u{301}👩🏽‍💻", text]);
        assert_eq!(jwm.features.system_ui.search_query(), Some(text));
        assert_eq!(
            jwm.features
                .system_ui
                .selected_search_text(jwm.system_ui_query_replace),
            Some(text)
        );
    }
}

#[test]
fn panel_copy_obeys_locks_pending_updates_failures_and_explicit_bindings() {
    use crate::jwm::features::SystemUiState;
    use crate::jwm::types::WMKey;

    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    jwm.features.system_ui = SystemUiState::info("Keys", vec!["Help".into()]);
    jwm.type_system_ui_character('字');
    jwm.sync_system_ui(&mut backend);
    let press = |jwm: &mut Jwm, backend: &mut ConfigureReplyBackend, key| {
        dispatch_shell_test_key(jwm, backend, &input, key, Mods::CONTROL, false);
    };
    press(&mut jwm, &mut backend, keys::KEY_a);
    jwm.system_ui_dirty = true;
    press(&mut jwm, &mut backend, keys::KEY_c);
    backend.session_locked = true;
    press(&mut jwm, &mut backend, keys::KEY_c);
    backend.session_locked = false;
    let number = jwm.state.monitors[jwm.state.sel_mon.unwrap()].num;
    jwm.features.monitor_lock.lock(number, (0, 0, 800, 600));
    press(&mut jwm, &mut backend, keys::KEY_c);
    jwm.features.monitor_lock.unlock(number);
    assert!(backend.clipboard_text_attempts.is_empty());
    backend.accept_clipboard_text = false;
    press(&mut jwm, &mut backend, keys::KEY_c);
    assert_eq!(backend.clipboard_text_attempts, ["字"]);
    assert!(jwm.features.clipboard.is_empty());
    assert!(
        backend
            .toast_log
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "Could not copy text")
    );
    assert_eq!(jwm.features.system_ui.search_query(), Some("字"));
    jwm.key_bindings.push(WMKey::new(
        Mods::CONTROL,
        keys::KEY_c,
        Some(Jwm::calendar),
        WMArgEnum::Int(0),
    ));
    jwm.sync_system_ui(&mut backend);
    assert!(
        !backend
            .system_ui_hint
            .as_deref()
            .unwrap()
            .contains("Ctrl+C copy")
    );
    press(&mut jwm, &mut backend, keys::KEY_c);
    assert!(jwm.features.system_ui.is_calendar());
    assert_eq!(backend.clipboard_text_attempts, ["字"]);
}

#[test]
fn clipboard_review_and_appearance_footer_do_not_publish_the_background_query() {
    use crate::backend::api::PreviewAction;
    use crate::jwm::features::SystemUiState;

    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    for mut panel in [
        SystemUiState::clipboard_picker(&jwm.features.clipboard),
        SystemUiState::appearance_picker(&crate::config::CONFIG.load()),
    ] {
        if panel.is_appearance_picker() {
            panel.prefill_appearance_query("font");
            panel.set_preview_focus(Some(PreviewAction::Keep));
        } else {
            panel.push_clipboard_query('x', &jwm.features.clipboard);
        }
        assert!(panel.selected_search_text(true).is_some());
        assert_eq!(panel.copyable_search_text(true), None);
        jwm.features.system_ui = panel;
        jwm.system_ui_query_replace = true;
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert!(backend.clipboard_text_attempts.is_empty());
    }
}

#[test]
fn changing_layouts_affects_search_text_but_keeps_actions_on_the_base_key() {
    use crate::jwm::types::WMKey;
    use std::sync::atomic::Ordering::Relaxed;
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    jwm.features.system_ui = repeat_test_launcher();
    let mut press = |jwm: &mut Jwm, base, levels, mods| {
        *input.alternate_levels.lock().unwrap() = levels;
        dispatch_shell_test_key(jwm, &mut backend, &input, base, mods, false);
    };
    let none = Mods::empty();
    let shift = Mods::SHIFT;
    let german_z = Some([keys::KEY_y, keys::KEY_Y]);
    let german_seven = Some([keys::KEY_7, keys::KEY_slash]);
    input.second_level.store(keys::KEY_ampersand, Relaxed);
    press(&mut jwm, keys::KEY_z, None, none);
    press(&mut jwm, keys::KEY_7, None, shift);
    press(&mut jwm, keys::KEY_z, german_z, none);
    press(&mut jwm, keys::KEY_7, german_seven, shift);
    press(&mut jwm, keys::KEY_z, german_z, Mods::CAPS);
    press(&mut jwm, keys::KEY_z, german_z, shift | Mods::CAPS);
    press(
        &mut jwm,
        keys::KEY_z,
        Some([0x0100_044f, 0x0100_042f]),
        none,
    );
    press(
        &mut jwm,
        keys::KEY_z,
        Some([0x0100_044f, 0x0100_042f]),
        shift,
    );
    press(&mut jwm, keys::KEY_z, None, none);
    press(&mut jwm, keys::KEY_7, None, shift);
    press(&mut jwm, keys::KEY_F1, german_z, shift);
    assert_eq!(jwm.features.system_ui.search_query(), Some("z&y/yYяЯz&"));
    jwm.key_bindings = vec![WMKey::new(
        shift,
        keys::KEY_7,
        Some(Jwm::app_launcher),
        WMArgEnum::Int(0),
    )];
    press(&mut jwm, keys::KEY_7, german_seven, shift);
    assert!(!jwm.features.system_ui.is_active());
}

#[test]
fn dead_keys_and_level_selectors_follow_the_active_layout_only_for_search_text() {
    use crate::jwm::types::WMKey;
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    jwm.features.system_ui = repeat_test_launcher();
    let mut press = |jwm: &mut Jwm, base, levels, mods| {
        *input.alternate_levels.lock().unwrap() = levels;
        dispatch_shell_test_key(jwm, &mut backend, &input, base, mods, false);
    };
    let shift = Mods::SHIFT;
    // The same physical key is a dead accent in DE and '=' / '+' in US.
    let punctuation = Some([keys::KEY_equal, keys::KEY_plus]);
    press(&mut jwm, keys::KEY_dead_acute, punctuation, Mods::empty());
    press(&mut jwm, keys::KEY_dead_acute, punctuation, shift);
    input.second_level.store(
        keys::KEY_dead_circumflex,
        std::sync::atomic::Ordering::Relaxed,
    );
    press(&mut jwm, keys::KEY_6, None, shift);
    press(
        &mut jwm,
        keys::KEY_equal,
        Some([keys::KEY_dead_acute, 0]),
        Mods::empty(),
    );
    press(&mut jwm, keys::KEY_6, Some([keys::KEY_6, 0]), shift);
    assert_eq!(jwm.features.system_ui.search_query(), Some("=+"));

    let alternate = Some([keys::KEY_at, keys::KEY_EuroSign]);
    press(&mut jwm, keys::KEY_q, alternate, Mods::MOD5);
    press(&mut jwm, keys::KEY_e, alternate, Mods::MOD3 | shift);
    press(&mut jwm, keys::KEY_q, alternate, Mods::CONTROL | Mods::ALT);
    press(&mut jwm, keys::KEY_F1, alternate, Mods::MOD5);
    assert_eq!(jwm.features.system_ui.search_query(), Some("=+@€"));
    jwm.key_bindings.push(WMKey::new(
        Mods::MOD5,
        keys::KEY_q,
        Some(Jwm::calendar),
        WMArgEnum::Int(0),
    ));
    press(&mut jwm, keys::KEY_q, alternate, Mods::MOD5);
    assert!(jwm.features.system_ui.is_calendar());
}

#[test]
fn slash_follows_the_active_layout_but_control_f_and_word_edits_keep_their_keys() {
    use crate::jwm::features::{SystemUiState, system_ui::ControlCenterInputs};
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    let mut press = |jwm: &mut Jwm, base, text, mods| {
        *input.alternate_levels.lock().unwrap() = Some([text, 0]);
        dispatch_shell_test_key(jwm, &mut backend, &input, base, mods, false);
    };
    let hub = SystemUiState::control_center(&ControlCenterInputs {
        shell_hub: true,
        ..Default::default()
    });
    let notices = SystemUiState::notification_center(&jwm.features.notifications, 1_000);
    for panel in [hub, notices] {
        jwm.features.system_ui = panel;
        press(&mut jwm, keys::KEY_slash, keys::KEY_minus, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), None);
        press(&mut jwm, keys::KEY_minus, keys::KEY_slash, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
        press(&mut jwm, keys::KEY_slash, keys::KEY_minus, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), Some("-"));
        press(&mut jwm, keys::KEY_Escape, keys::KEY_z, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), None);
        press(&mut jwm, keys::KEY_f, keys::KEY_z, Mods::CONTROL);
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
        press(&mut jwm, keys::KEY_z, keys::KEY_y, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), Some("y"));
        press(&mut jwm, keys::KEY_w, keys::KEY_q, Mods::CONTROL);
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
    }
}

#[test]
fn keypad_navigation_edits_graphemes_without_rebinding_panel_actions() {
    use crate::jwm::types::WMKey;
    use std::sync::atomic::Ordering;
    let (mut jwm, mut backend, input, _) = notification_copy_fixture();
    let mut press = |jwm: &mut Jwm, key, mods| {
        dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, false);
    };
    let none = Mods::empty();
    let ctrl = Mods::CONTROL;
    let selected = jwm.features.system_ui.selected_notification();
    assert!(selected.is_some());
    press(&mut jwm, keys::KEY_KP_Delete, none);
    assert_eq!(jwm.features.system_ui.selected_notification(), selected);
    press(&mut jwm, keys::KEY_f, ctrl);
    press(&mut jwm, keys::KEY_KP_Delete, none);
    assert_eq!(jwm.features.system_ui.selected_notification(), selected);

    jwm.features.system_ui = repeat_test_launcher();
    for ch in "ab cd👩🏽‍💻".chars() {
        jwm.features.system_ui.push_char(ch);
    }
    input
        .second_level
        .store(keys::KEY_KP_Left, Ordering::Relaxed);
    press(&mut jwm, keys::KEY_KP_Left, Mods::NUMLOCK);
    assert_eq!(jwm.features.system_ui.search_cursor(), None);
    press(&mut jwm, keys::KEY_KP_Left, none);
    assert_eq!(jwm.features.system_ui.search_cursor().unwrap().caret, 5);
    press(&mut jwm, keys::KEY_KP_Right, Mods::SHIFT);
    assert_eq!(
        jwm.features.system_ui.selected_search_text(false),
        Some("👩🏽‍💻")
    );
    press(&mut jwm, keys::KEY_KP_Delete, none);
    assert_eq!(jwm.features.system_ui.search_query(), Some("ab cd"));
    press(&mut jwm, keys::KEY_KP_Home, ctrl);
    assert_eq!(jwm.features.system_ui.search_cursor().unwrap().caret, 0);
    press(&mut jwm, keys::KEY_KP_Right, ctrl | Mods::SHIFT);
    assert_eq!(
        jwm.features.system_ui.selected_search_text(false),
        Some("ab")
    );
    press(&mut jwm, keys::KEY_KP_End, ctrl);
    assert_eq!(jwm.features.system_ui.search_cursor(), None);

    // A regular Left binding must not capture KP_Left. Only the exact
    // keypad binding takes precedence over word navigation.
    let binding = |key| WMKey::new(ctrl, key, Some(Jwm::app_launcher), WMArgEnum::Int(0));
    jwm.key_bindings = vec![binding(keys::KEY_Left)];
    press(&mut jwm, keys::KEY_KP_Left, ctrl);
    assert_eq!(jwm.features.system_ui.search_cursor().unwrap().caret, 3);
    input.second_level.store(keys::KEY_KP_4, Ordering::Relaxed);
    press(&mut jwm, keys::KEY_KP_Left, Mods::NUMLOCK);
    assert_eq!(jwm.features.system_ui.search_query(), Some("ab 4cd"));
    jwm.key_bindings = vec![binding(keys::KEY_KP_Left)];
    press(&mut jwm, keys::KEY_KP_Left, ctrl);
    assert!(!jwm.features.system_ui.is_active());
}

#[test]
fn keypad_delete_never_removes_a_clipboard_row_or_arms_a_clear() {
    let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
    let originals = jwm.clipboard_json();
    for mods in [Mods::empty(), Mods::CONTROL] {
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_KP_Delete,
            mods,
            false,
        );
        assert!(!jwm.features.system_ui.clipboard_clear_pending());
        assert_eq!(jwm.clipboard_json(), originals);
    }
}

#[test]
fn keypad_text_uses_the_layout_only_in_an_editable_search_with_num_lock() {
    use crate::jwm::types::WMKey;
    let (mut jwm, mut backend, input, _) = notification_copy_fixture();
    let lock = Mods::NUMLOCK;
    let mut press = |jwm: &mut Jwm, key, mods, level| {
        input
            .second_level
            .store(level, std::sync::atomic::Ordering::Relaxed);
        dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, false);
    };
    let selected = jwm.features.system_ui.selected_notification();
    press(&mut jwm, keys::KEY_KP_End, lock, keys::KEY_KP_8);
    assert_eq!(jwm.features.system_ui.search_query(), None);
    assert_eq!(jwm.features.system_ui.selected_notification(), selected);
    press(&mut jwm, keys::KEY_f, Mods::CONTROL, 0);
    press(&mut jwm, keys::KEY_KP_End, lock, keys::KEY_KP_8);
    assert_eq!(jwm.features.system_ui.search_query(), Some("8"));

    jwm.features.system_ui = repeat_test_launcher();
    for mods in [
        Mods::empty(),
        lock | Mods::SHIFT,
        lock | Mods::CONTROL,
        lock | Mods::ALT,
    ] {
        press(&mut jwm, keys::KEY_KP_End, mods, keys::KEY_KP_1);
    }
    for level in [
        0,
        keys::KEY_KP_End,
        keys::KEY_Return,
        keys::KEY_x,
        keys::KEY_period,
    ] {
        press(&mut jwm, keys::KEY_KP_End, lock, level);
    }
    press(&mut jwm, keys::KEY_KP_Delete, lock, keys::KEY_x);
    press(
        &mut jwm,
        keys::KEY_KP_Delete,
        lock | Mods::SHIFT,
        keys::KEY_period,
    );
    assert_eq!(jwm.features.system_ui.search_query(), Some(""));
    press(&mut jwm, keys::KEY_equal, lock, 0);
    press(
        &mut jwm,
        keys::KEY_KP_End,
        lock | Mods::CAPS,
        keys::KEY_KP_1,
    );
    press(&mut jwm, keys::KEY_KP_Delete, lock, keys::KEY_KP_Decimal);
    press(&mut jwm, keys::KEY_KP_Insert, lock, keys::KEY_KP_0);
    assert_eq!(jwm.features.system_ui.search_query(), Some("=1.0"));
    for (level, expected) in [
        (keys::KEY_KP_Separator, ","),
        (keys::KEY_comma, ","),
        (keys::KEY_period, "."),
        (0x0100_066b, "\u{066b}"),
    ] {
        press(&mut jwm, keys::KEY_a, Mods::CONTROL, 0);
        press(&mut jwm, keys::KEY_KP_Delete, lock, level);
        assert_eq!(jwm.features.system_ui.search_query(), Some(expected));
        press(&mut jwm, keys::KEY_z, Mods::CONTROL, 0);
        assert_eq!(
            jwm.features.system_ui.selected_search_text(false),
            Some("=1.0")
        );
    }

    jwm.key_bindings = vec![WMKey::new(
        Mods::ALT,
        keys::KEY_KP_End,
        Some(Jwm::app_launcher),
        WMArgEnum::Int(0),
    )];
    press(&mut jwm, keys::KEY_KP_End, lock | Mods::ALT, keys::KEY_KP_8);
    assert!(!jwm.features.system_ui.is_active());
}

#[test]
fn query_undo_restores_select_all_but_plain_clear_keeps_the_caret() {
    let ctrl = Mods::CONTROL;
    for (key, mods) in [
        (keys::KEY_Delete, Mods::empty()),
        (keys::KEY_BackSpace, Mods::empty()),
        (keys::KEY_BackSpace, ctrl),
        (keys::KEY_w, ctrl),
        (keys::KEY_u, ctrl),
    ] {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        let original = "曲 👩🏽‍💻";
        for ch in original.chars() {
            jwm.features.system_ui.push_char(ch);
        }
        let mut press = |jwm: &mut Jwm, key, mods| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, false);
        };
        press(&mut jwm, keys::KEY_a, ctrl);
        press(&mut jwm, key, mods);
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
        assert!(!jwm.system_ui_query_replace);
        press(&mut jwm, keys::KEY_z, ctrl);
        assert_eq!(
            jwm.features.system_ui.selected_search_text(false),
            Some(original)
        );
        press(&mut jwm, keys::KEY_y, ctrl);
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
        press(&mut jwm, keys::KEY_z, ctrl);
        press(&mut jwm, keys::KEY_x, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), Some("x"));

        press(&mut jwm, keys::KEY_u, ctrl);
        press(&mut jwm, keys::KEY_z, ctrl);
        assert_eq!(jwm.features.system_ui.search_cursor(), None);
        press(&mut jwm, keys::KEY_y, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), Some("xy"));
    }
}

#[test]
fn query_undo_unfinished_launcher_return_only_collapses_a_full_selection() {
    let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
    jwm.features.system_ui = repeat_test_launcher();
    let original = "=2 h to mi";
    for ch in original.chars() {
        jwm.features.system_ui.push_char(ch);
    }
    let mut press = |jwm: &mut Jwm, key, mods| {
        dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, false);
    };
    press(&mut jwm, keys::KEY_Left, Mods::SHIFT);
    press(&mut jwm, keys::KEY_Return, Mods::empty());
    assert_eq!(
        jwm.features.system_ui.selected_search_text(false),
        Some("i")
    );
    press(&mut jwm, keys::KEY_a, Mods::CONTROL);
    for ch in "=7+6".chars() {
        jwm.type_system_ui_character(ch);
    }
    press(&mut jwm, keys::KEY_z, Mods::CONTROL);
    assert_eq!(
        jwm.features.system_ui.selected_search_text(false),
        Some(original)
    );
    press(&mut jwm, keys::KEY_Return, Mods::empty());
    assert!(jwm.features.system_ui.is_launcher());
    assert_eq!(jwm.features.system_ui.search_query(), Some(original));
    assert_eq!(jwm.features.system_ui.search_cursor(), None);
    assert!(!jwm.system_ui_query_replace);
    press(&mut jwm, keys::KEY_n, Mods::empty());
    assert_eq!(jwm.features.system_ui.computed_result(), Some("120"));
}
