use super::*;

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
        let open = list.row_at_index(1).unwrap();
        for query in ["open", "打开", "Ctrl+O"] {
            palette.search.set_text(query);
            assert_eq!(list.selected_row().as_ref(), Some(&open));
            assert_eq!(open.index(), 0);
        }
        assert_eq!(position.text(), "1/1");
        palette.search.set_text("no match");
        assert_eq!(position.text(), "0/0");
        palette.search.emit_activate();
        assert!(calls.borrow().is_empty());
        assert!(window.is_visible());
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
