use super::*;

#[gtk::test]
#[ignore = "requires a private GTK display"]
fn single_selection_ignores_outdated_rows_and_empty_notifications() {
    let list = gtk::ListBox::new();
    let first = gtk::ListBoxRow::new();
    let second = gtk::ListBoxRow::new();
    list.append(&first);
    list.append(&second);
    let events = Rc::new(RefCell::new(Vec::new()));
    let handler = results::connect_single_selection(&list, {
        let events = events.clone();
        move |row| events.borrow_mut().push(row)
    });
    list.select_row(Some(&second));
    list.emit_by_name::<()>("row-selected", &[&first]);
    list.emit_by_name::<()>("row-selected", &[&Option::<gtk::ListBoxRow>::None]);
    assert_eq!(&*events.borrow(), &[Some(1)]);
    list.unselect_all();
    list.emit_by_name::<()>("row-selected", &[&second]);
    list.remove(&first);
    list.emit_by_name::<()>("row-selected", &[&first]);
    assert_eq!(&*events.borrow(), &[Some(1), None]);
    list.select_row(Some(&second));
    assert_eq!(&*events.borrow(), &[Some(1), None, Some(0)]);
    list.disconnect(handler);
    list.unselect_all();
    assert_eq!(events.borrow().len(), 3);
}

/// Run in its own GTK process under a private display. Exercise a row that
/// remains first while its neighbours are filtered out and then returns
/// under a different index after clearing the query.
#[gtk::test]
#[ignore = "requires a private GTK display"]
fn palette_preserves_typed_identity_after_reordering_and_empty_results() {
    let provider = gtk::CssProvider::new();
    let issues = Rc::new(RefCell::new(Vec::new()));
    provider.connect_parsing_error({
        let issues = issues.clone();
        move |_, _, error| issues.borrow_mut().push(error.to_string())
    });
    provider.load_from_data(STYLES);
    assert!(issues.borrow().is_empty(), "{:?}", issues.borrow());

    for keyboard in [true, false] {
        let window = gtk::Window::new();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let palette = Palette::new(
            &window,
            Labels {
                search: "Search commands",
                placeholder: "Filter",
                empty: "No matching commands",
                clear: "Clear search",
                close: "Close",
                count: |position, total| format!("{position}/{total}"),
                hints: &[("Enter", "Run")],
            },
            vec![
                Command {
                    id: 11,
                    title: "Open recent",
                    keywords: &[],
                    shortcut: None,
                },
                Command {
                    id: 37,
                    title: "Open",
                    keywords: &["打开"],
                    shortcut: Some("Ctrl+O"),
                },
            ],
            matching,
            |entry| Row {
                title: entry.title,
                subtitle: None,
                icon: Some("document-open-symbolic"),
                badge: None,
                shortcut: entry.shortcut,
            },
            {
                let calls = calls.clone();
                let window = window.downgrade();
                move |command| {
                    assert!(window.upgrade().is_none_or(|window| !window.is_visible()));
                    calls.borrow_mut().push(command.id);
                }
            },
        );
        window.set_child(Some(&palette.root));
        window.present();
        let list = &palette.list;
        let position = palette
            .root
            .first_child()
            .unwrap()
            .last_child()
            .unwrap()
            .downcast::<gtk::Label>()
            .unwrap();
        assert_eq!(position.text(), "1/2");
        let retired = list.row_at_index(0).unwrap();
        let open = list.row_at_index(1).unwrap();
        for query in [
            "open",
            "打开",
            "Ctrl+O",
            "key:control 打开",
            "快捷键：Ｃｔｒｌ＋Ｏ",
        ] {
            palette.search.set_text(query);
            assert_eq!(list.selected_row().as_ref(), Some(&open));
            assert_eq!(open.index(), 0);
        }
        assert_eq!(position.text(), "1/1");
        // A delayed activation carries a row, not just its former number.
        // Neither a row owned by another list nor a removed row may run
        // the command currently occupying that number.
        assert!(retired.parent().is_none());
        let another = gtk::ListBox::new();
        let foreign = gtk::ListBoxRow::new();
        another.append(&foreign);
        for row in [&foreign, &retired] {
            list.emit_by_name::<()>("row-activated", &[row]);
            assert!(calls.borrow().is_empty(), "activation from a stale row");
            assert!(window.is_visible());
            assert_eq!(position.text(), "1/1");
        }
        for query in ["key:", "key:Ctrl+", "key:Alt open", "no match"] {
            palette.search.set_text(query);
            assert_eq!(position.text(), "0/0");
            palette.search.emit_activate();
            assert!(calls.borrow().is_empty());
            assert!(window.is_visible());
        }
        let clear = list
            .first_child()
            .unwrap()
            .last_child()
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap();
        assert_eq!(clear.label().as_deref(), Some("Clear search"));
        clear.emit_clicked();
        assert!(palette.search.text().is_empty());
        assert!(calls.borrow().is_empty());
        assert!(!clear.is_mapped());
        assert_eq!(position.text(), "1/2");
        assert_eq!(open.index(), 1);
        assert_eq!(list.selected_row().unwrap().index(), 0);
        list.select_row(Some(&open));
        assert_eq!(position.text(), "2/2");
        if keyboard {
            palette.search.emit_activate();
        } else {
            list.emit_by_name::<()>("row-activated", &[&open]);
        }
        palette.search.emit_activate();
        assert_eq!(*calls.borrow(), [37]);
    }
}

#[gtk::test]
#[ignore = "requires a private GTK display"]
fn form_default_responses_and_feedback_are_explicit() {
    use forms::{Action, Tone};
    let parent = gtk::Window::new();
    for role in [Action::Submit, Action::Confirm, Action::Destructive] {
        let dialog = forms::dialog(&parent, "Test", 400, "Cancel", "OK", role);
        let form = forms::Form::in_dialog(&dialog, "folder-symbolic", "Test", "Details");
        let entry = gtk::Entry::new();
        form.field("Name", &entry);
        let accept = dialog
            .widget_for_response(gtk::ResponseType::Accept)
            .unwrap();
        let cancel = dialog
            .widget_for_response(gtk::ResponseType::Cancel)
            .unwrap();
        let default = dialog.default_widget().unwrap();
        if role == Action::Submit {
            assert_eq!(default, accept);
            assert!(accept.has_css_class("suggested-action"));
        } else {
            assert_eq!(default, cancel);
            assert_eq!(gtk::prelude::GtkWindowExt::focus(&dialog), Some(cancel));
        }
        assert_eq!(
            accept.has_css_class("destructive-action"),
            role == Action::Destructive
        );
        dialog.destroy();
    }
    let hint = forms::feedback();
    forms::set_feedback(&hint, Tone::Error, "<invalid>");
    assert_eq!(hint.text(), "<invalid>");
    assert!(hint.has_css_class("jwm-hint-error"));
    forms::set_feedback(&hint, Tone::Warning, "Already exists");
    assert!(hint.has_css_class("jwm-hint-warning"));
    assert!(!hint.has_css_class("jwm-hint-error"));
    forms::set_feedback(&hint, Tone::Info, "");
    assert!(!hint.is_visible());
    assert!(!hint.has_css_class("jwm-hint-warning"));
    parent.destroy();
}

#[gtk::test]
#[ignore = "requires a private GTK display and GTK's built-in file chooser"]
fn native_file_chooser_lives_until_one_response_or_owner_teardown() {
    if glib::application_name().is_none() {
        glib::set_application_name("JWM GTK tests");
    }
    let settings = gtk::Settings::default().unwrap();
    let recent = settings.is_gtk_recent_files_enabled();
    settings.set_gtk_recent_files_enabled(false);
    for mode in ["accept", "cancel", "hidden", "destroyed", "reparented"] {
        let parent = gtk::Window::new();
        let trigger = gtk::Button::with_label("Save");
        parent.set_child(Some(&trigger));
        parent.present();
        trigger.grab_focus();
        let owner = parent.downgrade();
        let chooser = gtk::FileChooserNative::builder()
            .transient_for(&parent)
            .modal(true)
            .action(gtk::FileChooserAction::Save)
            .build();
        let folder = gtk::gio::File::for_path(std::env::temp_dir());
        let name = format!("test export-{}.md", std::process::id());
        chooser.set_current_folder(Some(&folder)).unwrap();
        chooser.set_current_name(&name);
        let expected = std::env::temp_dir().join(&name);
        let weak = chooser.downgrade();
        let replies = Rc::new(RefCell::new(Vec::new()));
        forms::present_file_chooser(&chooser, {
            let replies = replies.clone();
            move |file| replies.borrow_mut().push(file.and_then(|file| file.path()))
        });
        drop(chooser);
        let chooser = weak.upgrade().expect("chooser survived its caller");
        assert!(chooser.is_visible());
        let dialog = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|window| window.downcast::<gtk::FileChooserDialog>().ok())
            .find(|window| window.transient_for().as_ref() == Some(&parent))
            .expect("GTK built-in chooser");
        let context = glib::MainContext::default();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let selected = || dialog.file().and_then(|file| file.path());
        while !dialog.is_mapped()
            || !dialog.current_folder().is_some_and(|f| f.equal(&folder))
            || selected().as_ref() != Some(&expected)
        {
            assert!(
                std::time::Instant::now() < end,
                "chooser did not load: {:?}",
                selected()
            );
            if !context.iteration(false) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        let other = gtk::Window::new();
        gtk::prelude::GtkWindowExt::set_focus(&parent, None::<&gtk::Widget>);
        match mode {
            "hidden" => parent.set_visible(false),
            "destroyed" => parent.destroy(),
            "reparented" => {
                chooser.set_transient_for(Some(&other));
                dialog.response(gtk::ResponseType::Accept);
            }
            "cancel" => dialog.response(gtk::ResponseType::Cancel),
            _ => dialog.response(gtk::ResponseType::Accept),
        }
        drop(dialog);
        while replies.borrow().is_empty() {
            assert!(std::time::Instant::now() < end, "missing response, {mode}");
            if !context.iteration(false) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        for _ in 0..2 {
            chooser.emit_by_name::<()>("response", &[&i32::from(gtk::ResponseType::Accept)]);
        }
        assert_eq!(*replies.borrow(), [(mode == "accept").then_some(expected)]);
        assert!(!chooser.is_visible());
        if mode == "cancel" || mode == "accept" {
            assert_eq!(
                gtk::prelude::GtkWindowExt::focus(&parent),
                Some(trigger.upcast())
            );
        }
        drop(chooser);
        assert!(weak.upgrade().is_none());
        other.destroy();
        parent.destroy();
        drop(parent);
        while context.pending() {
            context.iteration(false);
        }
        assert!(owner.upgrade().is_none());
    }
    settings.set_gtk_recent_files_enabled(recent);
}

#[gtk::test]
#[ignore = "requires a private GTK display"]
fn menu_dispatches_once_per_open_and_skips_insensitive_actions() {
    let window = gtk::Window::new();
    let owner = gtk::Button::with_label("Bookmarks");
    window.set_child(Some(&owner));
    let calls = Rc::new(Cell::new(0usize));
    menu::attach(
        &owner,
        [menu::Item {
            action: 1usize,
            label: "Remove",
            icon: "user-trash-symbolic",
            widget_name: "test-remove",
            destructive: true,
        }],
        {
            let calls = calls.clone();
            move |value| calls.set(calls.get() + value)
        },
    );
    window.present();
    let menu = owner.last_child().and_downcast::<gtk::Popover>().unwrap();
    let button = menu
        .child()
        .unwrap()
        .first_child()
        .and_downcast::<gtk::Button>()
        .unwrap();
    assert!(button.has_css_class("destructive-action"));
    for n in 0..2 {
        menu.popup();
        button.set_sensitive(false);
        button.emit_clicked();
        assert_eq!(calls.get(), n);
        button.set_sensitive(true);
        button.emit_clicked();
        button.emit_clicked();
        assert_eq!(calls.get(), n + 1);
    }
    window.destroy();
}

#[gtk::test]
#[ignore = "requires a private GTK display"]
fn confirmation_resolves_once_even_with_a_retained_dialog_and_duplicate_input() {
    use forms::{Action, Form};
    for response in [
        gtk::ResponseType::Accept,
        gtk::ResponseType::Cancel,
        gtk::ResponseType::DeleteEvent,
    ] {
        let parent = gtk::Window::new();
        let trigger = gtk::Button::with_label("Details");
        parent.set_child(Some(&trigger));
        parent.present();
        trigger.grab_focus();
        let dialog = forms::dialog(&parent, "Review", 420, "Cancel", "Apply", Action::Confirm);
        let form = Form::in_dialog(&dialog, "edit-undo-symbolic", "Review", "");
        let body = "中文/".repeat(512);
        let detail = form.details(&body);
        assert_eq!(detail.text(), body);
        let completed = Rc::new(RefCell::new(Vec::new()));
        let outcome = completed.clone();
        forms::present_confirmation(&dialog, move |applied| outcome.borrow_mut().push(applied));
        let cancel = dialog
            .widget_for_response(gtk::ResponseType::Cancel)
            .unwrap();
        assert_eq!(
            gtk::prelude::GtkWindowExt::focus(&dialog),
            Some(cancel.clone())
        );
        assert_eq!(dialog.default_widget(), Some(cancel));
        gtk::prelude::GtkWindowExt::set_focus(&parent, None::<&gtk::Widget>);
        dialog.response(response);
        assert!(!dialog.is_visible());
        assert_eq!(
            gtk::prelude::GtkWindowExt::focus(&parent),
            Some(trigger.upcast())
        );
        dialog.response(gtk::ResponseType::Accept);
        dialog.destroy();
        assert_eq!(*completed.borrow(), [response == gtk::ResponseType::Accept]);
        parent.destroy();
    }
}

#[gtk::test]
#[ignore = "requires a private GTK display"]
fn retained_confirmation_releases_its_owner_on_native_teardown() {
    for parent_first in [false, true] {
        let parent = gtk::Window::new();
        parent.present();
        let owner = parent.downgrade();
        let dialog = forms::dialog(
            &parent,
            "Review",
            420,
            "Cancel",
            "Apply",
            forms::Action::Confirm,
        );
        let outcomes = Rc::new(RefCell::new(Vec::new()));
        let calls = outcomes.clone();
        forms::present_confirmation(&dialog, move |yes| calls.borrow_mut().push(yes));
        let detached = Rc::new(Cell::new(false));
        dialog.connect_transient_for_notify({
            let detached = detached.clone();
            move |child| detached.set(child.transient_for().is_none())
        });
        dialog.set_visible(false);
        assert!(!detached.get());
        assert_eq!(dialog.transient_for().as_ref(), Some(&parent));
        dialog.present();
        if !parent_first {
            dialog.response(gtk::ResponseType::Cancel);
        }
        parent.close();
        assert!(!dialog.is_visible(), "the caller still holds both windows");
        assert!(detached.get());
        assert_eq!(*outcomes.borrow(), [false]);
        drop(parent);
        let context = glib::MainContext::default();
        while context.pending() {
            context.iteration(false);
        }
        assert!(owner.upgrade().is_none());
        assert!(!dialog.is_visible());
        assert!(detached.get());
        dialog.response(gtk::ResponseType::Accept);
        assert_eq!(*outcomes.borrow(), [false]);
        drop(dialog);
    }
}

#[gtk::test]
#[ignore = "requires a private GTK display"]
fn transient_teardown_respects_reparenting_and_explicit_lifetime_overrides() {
    for mode in ["default", "independent", "reparented", "child"] {
        let owner = gtk::Window::new();
        let other = gtk::Window::new();
        owner.present();
        other.present();
        let child = gtk::Window::new();
        forms::bind_transient_window(&child, &owner);
        child.present();
        owner.set_visible(false);
        assert_eq!(child.transient_for().as_ref(), Some(&owner));
        owner.present();
        owner.connect_close_request(|_| glib::Propagation::Stop);
        owner.close();
        assert!(owner.is_visible() && child.is_visible());
        match mode {
            "independent" => child.set_destroy_with_parent(false),
            "reparented" => child.set_transient_for(Some(&other)),
            "child" => {
                let weak = child.downgrade();
                child.destroy();
                drop(child);
                assert!(weak.upgrade().is_none());
                owner.destroy();
                other.destroy();
                continue;
            }
            _ => (),
        }
        owner.destroy();
        if mode == "default" {
            assert!(!child.is_visible());
            assert!(child.transient_for().is_none());
        } else {
            assert!(child.is_visible());
            child.destroy();
        }
        other.destroy();
    }
}

#[gtk::test]
#[ignore = "requires a private GTK display"]
fn confirmation_cancels_on_teardown_or_missing_owner() {
    use forms::Action;
    for mode in ["destroy", "parent", "hidden", "disabled", "reparented"] {
        let parent = gtk::Window::new();
        parent.present();
        let other = gtk::Window::new();
        other.present();
        let dialog = forms::dialog(
            &parent,
            "Review",
            380,
            "Cancel",
            "Remove",
            Action::Destructive,
        );
        let outcomes = Rc::new(RefCell::new(Vec::new()));
        let calls = outcomes.clone();
        forms::present_confirmation(&dialog, move |yes| calls.borrow_mut().push(yes));
        match mode {
            "destroy" => dialog.destroy(),
            "parent" => parent.destroy(),
            "hidden" => parent.set_visible(false),
            "disabled" => dialog.set_response_sensitive(gtk::ResponseType::Accept, false),
            _ => dialog.set_transient_for(Some(&other)),
        }
        if mode == "destroy" {
            assert_eq!(
                *outcomes.borrow(),
                [false],
                "retained dialog leaked its decision"
            );
        }
        dialog.response(gtk::ResponseType::Accept);
        if mode == "disabled" {
            assert!(dialog.is_visible() && outcomes.borrow().is_empty());
        }
        dialog.response(gtk::ResponseType::Cancel);
        assert_eq!(*outcomes.borrow(), [false], "{mode}");
        parent.destroy();
        other.destroy();
    }
}

#[gtk::test]
#[ignore = "requires a private GTK display"]
fn editor_revalidates_before_commit_and_respects_the_next_focus_target() {
    use forms::{Action, Tone};
    let parent = gtk::Window::new();
    let first = gtk::Button::with_label("New");
    let second = gtk::Button::with_label("Go to result");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    row.append(&first);
    row.append(&second);
    parent.set_child(Some(&row));
    parent.present();
    first.grab_focus();
    let dialog = forms::dialog(&parent, "Edit", 380, "Cancel", "Save", Action::Submit);
    let entry = gtk::Entry::new();
    let message = forms::feedback();
    dialog.content_area().append(&entry);
    dialog.content_area().append(&message);
    let outcomes = Rc::new(RefCell::new(Vec::new()));
    let calls = outcomes.clone();
    forms::present_editor(
        &dialog,
        &entry,
        {
            let entry = entry.clone();
            move || (!entry.text().is_empty()).then(|| entry.text().to_string())
        },
        {
            let second = second.clone();
            move |value| {
                calls.borrow_mut().push(value);
                second.grab_focus();
            }
        },
    );
    let focus = gtk::prelude::GtkWindowExt::focus(&dialog).unwrap();
    assert!(focus.is_ancestor(&entry) || focus == entry);
    dialog.response(gtk::ResponseType::Accept);
    assert!(outcomes.borrow().is_empty() && dialog.is_visible());
    forms::set_field_feedback(&entry, &message, Tone::Error, "<invalid>");
    assert!(entry.has_css_class("error") && message.is_visible());
    assert_eq!(message.text(), "<invalid>");
    forms::set_field_feedback(&entry, &message, Tone::Warning, "Review this");
    assert!(entry.has_css_class("warning") && !entry.has_css_class("error"));
    forms::set_field_feedback(&entry, &message, Tone::Info, "");
    assert!(!entry.has_css_class("warning") && !message.is_visible());
    entry.set_text("保存");
    dialog.response(gtk::ResponseType::Accept);
    dialog.response(gtk::ResponseType::Cancel);
    assert_eq!(*outcomes.borrow(), [Some("保存".to_owned())]);
    assert_eq!(
        gtk::prelude::GtkWindowExt::focus(&parent),
        Some(second.upcast())
    );
    parent.destroy();
}

#[gtk::test]
#[ignore = "requires a private GTK display"]
fn editor_never_applies_when_validation_closes_the_dialog() {
    let parent = gtk::Window::new();
    parent.present();
    for candidate in [None, Some("stale")] {
        let dialog = forms::dialog(
            &parent,
            "Name",
            380,
            "Cancel",
            "Save",
            forms::Action::Submit,
        );
        let entry = gtk::Entry::new();
        dialog.content_area().append(&entry);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let outcomes = seen.clone();
        forms::present_editor(
            &dialog,
            &entry,
            {
                let weak = dialog.downgrade();
                move || {
                    weak.upgrade().unwrap().destroy();
                    candidate
                }
            },
            move |value| outcomes.borrow_mut().push(value),
        );
        dialog.response(gtk::ResponseType::Accept);
        dialog.response(gtk::ResponseType::Accept);
        assert_eq!(*seen.borrow(), [None]);
    }
    parent.destroy();
}

#[link(name = "gtk-4")]
unsafe extern "C" {
    fn gtk_test_accessible_has_relation(
        accessible: *mut gtk::ffi::GtkAccessible,
        relation: gtk::ffi::GtkAccessibleRelation,
    ) -> glib::ffi::gboolean;
    fn gtk_test_accessible_check_state(
        accessible: *mut gtk::ffi::GtkAccessible,
        state: gtk::ffi::GtkAccessibleState,
        ...
    ) -> *mut std::ffi::c_char;
}

#[gtk::test]
#[ignore = "requires a private GTK display with GTK_A11Y=test"]
fn busy_updates_preserve_the_selected_accessible_state() {
    assert_eq!(std::env::var("GTK_A11Y").as_deref(), Ok("test"));
    let widget = gtk::ListBoxRow::new();
    for selected in [true, false] {
        accessibility::set_selected(&widget, selected);
        for busy in [true, false, true, false] {
            accessibility::set_busy(&widget, busy);
            for (state, expected) in [
                (gtk::ffi::GTK_ACCESSIBLE_STATE_BUSY, busy),
                (gtk::ffi::GTK_ACCESSIBLE_STATE_SELECTED, selected),
            ] {
                // SAFETY: both GTK state checks take one promoted gint.
                // Any failure message is an owned GTK string.
                let failure: Option<glib::GString> = unsafe {
                    glib::translate::from_glib_full(gtk_test_accessible_check_state(
                        widget.as_ptr().cast(),
                        state,
                        i32::from(expected),
                    ))
                };
                assert!(failure.is_none(), "{state}={expected}: {failure:?}");
            }
        }
    }
}

#[gtk::test]
#[ignore = "requires a private GTK display with GTK_A11Y=test"]
fn validation_exposes_and_retires_the_accessible_description() {
    assert_eq!(
        std::env::var("GTK_A11Y").as_deref(),
        Ok("test"),
        "enable the GTK test accessibility backend"
    );
    use forms::Tone;
    use gtk::ffi;
    let entry = gtk::Entry::new();
    let message = forms::feedback();
    for (tone, text, invalid) in [
        (
            Tone::Error,
            "Invalid path",
            ffi::GTK_ACCESSIBLE_INVALID_TRUE,
        ),
        (
            Tone::Warning,
            "Name taken",
            ffi::GTK_ACCESSIBLE_INVALID_FALSE,
        ),
        (Tone::Info, "", ffi::GTK_ACCESSIBLE_INVALID_FALSE),
    ] {
        forms::set_field_feedback(&entry, &message, tone, text);
        let target = entry.as_ptr().cast();
        // SAFETY: GTK expects one promoted integer for the invalid state.
        // A diagnostic, if present, is an owned GTK string.
        let (failure, linked): (Option<glib::GString>, bool) = unsafe {
            (
                glib::translate::from_glib_full(gtk_test_accessible_check_state(
                    target,
                    ffi::GTK_ACCESSIBLE_STATE_INVALID,
                    invalid,
                )),
                gtk_test_accessible_has_relation(target, ffi::GTK_ACCESSIBLE_RELATION_DESCRIBED_BY)
                    != 0,
            )
        };
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(linked, !text.is_empty());
    }
}
#[gtk::test]
#[ignore = "requires a private GTK display"]
fn palette_late_results_keep_the_query_selection_and_activation_identity() {
    for filtered in [false, true] {
        let window = gtk::Window::builder()
            .default_width(430)
            .default_height(320)
            .build();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let renders = Cell::new(0);
        let unfiltered = Rc::new(Cell::new(0));
        let (palette, updates) = Palette::with_updates(
            &window,
            Labels {
                search: "Search commands",
                placeholder: "Filter",
                empty: "No matches",
                clear: "Clear search",
                close: "Close",
                count: |i, n| format!("{i}/{n}"),
                hints: &[],
            },
            vec![(3, "project A".to_owned()), (4, "project Z".to_owned())],
            {
                let unfiltered = unfiltered.clone();
                move |catalog, query| {
                    if query.is_empty() {
                        unfiltered.set(unfiltered.get() + 1);
                    }
                    let mut indices: Vec<_> = (0..catalog.len())
                        .filter(|&i| catalog[i].1.contains(query))
                        .collect();
                    indices.sort_by_key(|&i| &catalog[i].1);
                    indices
                }
            },
            |(_, label)| {
                renders.set(renders.get() + 1);
                Row {
                    title: label,
                    subtitle: None,
                    icon: None,
                    badge: None,
                    shortcut: None,
                }
            },
            {
                let calls = calls.clone();
                move |item| calls.borrow_mut().push(item.0)
            },
        );
        window.set_child(Some(&palette.root));
        window.present();
        let count = palette
            .root
            .first_child()
            .unwrap()
            .last_child()
            .unwrap()
            .downcast::<gtk::Label>()
            .unwrap();
        palette.search.grab_focus();
        let query = if filtered { "remote" } else { "project" };
        palette.search.set_text("project A");
        palette.search.set_text(query);
        assert_eq!(
            unfiltered.get(),
            1,
            "replacement briefly exposed all commands"
        );
        palette.search.select_region(1, 4);
        let selected = palette.list.row_at_index(1);
        palette.list.select_row(selected.as_ref());
        updates.append(vec![(7, "project B".into()), (9, "remote link".into())]);
        assert_eq!(palette.search.text(), query);
        assert_eq!(palette.search.selection_bounds(), Some((1, 4)));
        assert_eq!(renders.get(), 4);
        if filtered {
            assert_eq!(count.text(), "1/1");
        } else {
            assert_eq!(count.text(), "3/3");
            let chosen = selected.unwrap();
            assert_eq!(palette.list.selected_row().as_ref(), Some(&chosen));
            chosen.grab_focus();
            updates.append(vec![(15, "project ZZ".into())]);
            assert_eq!(count.text(), "3/4");
            updates.append((20..60).map(|id| (id, format!("project {id}"))).collect());
            assert_eq!(count.text(), "43/44");
            assert_eq!(palette.list.selected_row().as_ref(), Some(&chosen));
            assert_eq!(
                gtk::prelude::GtkWindowExt::focus(&window).as_ref(),
                Some(chosen.upcast_ref::<gtk::Widget>())
            );
        }
        let rendered = renders.get();
        palette.search.emit_activate();
        assert_eq!(calls.borrow().as_slice(), [if filtered { 9 } else { 4 }]);
        assert!(!window.is_visible());
        updates.append(vec![(55, query.into())]);
        palette.search.emit_activate();
        assert_eq!(renders.get(), rendered);
        assert_eq!(calls.borrow().len(), 1);
    }
}
