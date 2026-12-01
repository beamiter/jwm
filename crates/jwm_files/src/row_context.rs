//! Context actions are bound to the committed directory and selection.
use crate::{context_scope::Scope, drop_copy_ui::RowDragView, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::FileKind;
use std::{cell::RefCell, rc::Rc};

fn clear(popup: &gtk::PopoverMenu) {
    popup.set_menu_model(None::<&gio::Menu>);
    popup.insert_action_group("row", None::<&gio::SimpleActionGroup>);
}

fn popup_for(child: &gtk::Widget, current: &RefCell<Option<gtk::PopoverMenu>>) -> gtk::PopoverMenu {
    if let Some(popup) = current.borrow().as_ref() {
        return popup.clone();
    }
    let popup = gtk::PopoverMenu::from_model(None::<&gio::Menu>);
    popup.set_parent(child);
    popup.set_widget_name("jwm-files-row-menu");
    popup.connect_closed(|popup| {
        let weak = popup.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(popup) = weak.upgrade()
                && !popup.is_visible()
            {
                clear(&popup);
            }
        });
    });
    current.replace(Some(popup.clone()));
    popup
}

fn selection(widget: &gtk::Widget) -> Option<(gtk::Widget, gtk::MultiSelection)> {
    let mut ancestor = widget.parent();
    while let Some(parent) = ancestor {
        let model = if let Some(list) = parent.downcast_ref::<gtk::ListView>() {
            list.model()
        } else if let Some(grid) = parent.downcast_ref::<gtk::GridView>() {
            grid.model()
        } else {
            ancestor = parent.parent();
            continue;
        };
        return Some((parent, model.and_downcast()?));
    }
    None
}

fn show(
    primary: &gtk::Widget,
    state: &crate::Shared,
    model: &FileRowModel,
    selection: &gtk::MultiSelection,
    popup: &gtk::PopoverMenu,
    anchor: gtk::gdk::Rectangle,
) {
    let selected = selection.selection().copy();
    let (scope, kind, can_duplicate, can_open_tabs, archive_actions) = {
        let browser = state.borrow();
        let Some(scope) = Scope::observe(&browser, model) else {
            return;
        };
        if selected.is_empty()
            || selection.model().as_ref() != Some(model.upcast_ref())
            || selected.maximum() as usize >= browser.entries.len()
        {
            return;
        }
        (
            Rc::new(scope),
            browser.entries[selected.minimum() as usize].kind,
            selected.size() <= jwm_file_core::COPY_BATCH_LIMIT as u64
                && crate::selection::positions(&selected).all(|position| {
                    let entry = &browser.entries[position as usize];
                    entry.kind != FileKind::Other && entry.identity.is_some()
                }),
            selected.size() < crate::saved_session::MAX_TABS as u64
                && crate::selection::positions(&selected).all(|position| {
                    let entry = &browser.entries[position as usize];
                    entry.kind == FileKind::Directory && entry.identity.is_some()
                }),
            crate::archive_ui::Action::ALL
                .into_iter()
                .filter(|command| command.accepts(&browser.entries, &selected))
                .collect::<Vec<_>>(),
        )
    };
    let single = selected.size() == 1;
    let actions = gio::SimpleActionGroup::new();
    let menu = gio::Menu::new();
    let mut sections = Vec::new();
    let mut names = vec![
        "copy-file",
        "cut-file",
        "move-to-home-trash",
        "item-properties",
    ];
    let open = gio::Menu::new();
    if single {
        names.extend(["open-selection", "rename", "copy-item-path"]);
        open.append(Some("打开"), Some("row.open-selection"));
    }
    if can_open_tabs {
        names.push("open-folder-in-tab");
        open.append(Some("在新标签页打开"), Some("row.open-folder-in-tab"));
    }
    if single && matches!(kind, FileKind::Regular | FileKind::Symlink) {
        names.push("open-with");
        open.append(Some("打开方式…"), Some("row.open-with"));
    }
    if single && kind == FileKind::Symlink {
        names.push("reveal-symlink-target");
        open.append(Some("定位链接目标"), Some("row.reveal-symlink-target"));
    }
    if open.n_items() != 0 {
        sections.push(open);
    }
    let files = gio::Menu::new();
    for command in archive_actions {
        names.push(command.name());
        command.append(&files, "row");
    }
    files.append(Some("复制"), Some("row.copy-file"));
    files.append(Some("剪切"), Some("row.cut-file"));
    if !single {
        names.push("rename");
        files.append(Some("批量重命名…"), Some("row.rename"));
    }
    files.append(Some("移到回收站"), Some("row.move-to-home-trash"));
    sections.push(files);
    let item = gio::Menu::new();
    if single {
        if kind == FileKind::Regular {
            names.push("quick-preview");
            item.append(Some("快速预览"), Some("row.quick-preview"));
        }
        item.append(Some("重命名…"), Some("row.rename"));
        item.append(Some("复制完整路径"), Some("row.copy-item-path"));
        if kind != FileKind::Other {
            names.push("new-symlink");
            item.append(Some("创建符号链接…"), Some("row.new-symlink"));
        }
    }
    if can_duplicate {
        names.push("duplicate-file");
        item.append(Some("创建副本"), Some("row.duplicate-file"));
    }
    item.append(Some("属性"), Some("row.item-properties"));
    sections.push(item);

    for name in names {
        let action = gio::SimpleAction::new(name, None);
        let (primary, popup, state, model, selection) = (
            primary.downgrade(),
            popup.downgrade(),
            Rc::downgrade(state),
            model.downgrade(),
            selection.downgrade(),
        );
        let (scope, selected) = (scope.clone(), selected.clone());
        action.connect_activate(move |action, _| {
            if let Some(popup) = popup.upgrade() {
                popup.popdown();
            }
            let (Some(primary), Some(state), Some(model), Some(selection)) = (
                primary.upgrade(),
                state.upgrade(),
                model.upgrade(),
                selection.upgrade(),
            ) else {
                return;
            };
            if !primary.is_mapped() {
                return;
            }
            primary.grab_focus();
            let current = {
                let browser = state.borrow();
                Scope::observe(&browser, &model).is_some_and(|current| scope.matches(&current))
                    && selected.equals(&selection.selection())
                    && selection.model().as_ref() == Some(model.upcast_ref())
            };
            if current {
                let _ = primary.activate_action(&format!("win.{}", action.name()), None);
            }
        });
        actions.add_action(&action);
    }
    for section in sections {
        menu.append_section(None, &section);
    }
    popup.insert_action_group("row", Some(&actions));
    popup.set_menu_model(Some(&menu));
    popup.set_pointing_to(Some(&anchor));
    popup.popup();
}

fn dismiss(current: &RefCell<Option<gtk::PopoverMenu>>) {
    let popup = current.borrow().clone();
    if let Some(popup) = popup {
        popup.popdown();
        clear(&popup);
    }
}

fn cleanup_on_destroy(child: &gtk::Widget, current: Rc<RefCell<Option<gtk::PopoverMenu>>>) {
    child.connect_destroy(move |_| {
        if let Some(popup) = current.take() {
            clear(&popup);
            popup.unparent();
        }
    });
}

pub(super) fn keyboard_opener(
    view: &gtk::Widget,
    state: &crate::Shared,
    model: &FileRowModel,
    selection: &gtk::MultiSelection,
) -> impl Fn(gtk::gdk::Rectangle) + Clone + 'static {
    let current = Rc::new(RefCell::new(None::<gtk::PopoverMenu>));
    view.connect_unmap({
        let current = current.clone();
        move |_| dismiss(&current)
    });
    model.connect_items_changed({
        let current = Rc::downgrade(&current);
        move |_, _, _, _| {
            if let Some(current) = current.upgrade() {
                dismiss(&current);
            }
        }
    });
    selection.connect_selection_changed({
        let current = Rc::downgrade(&current);
        move |_, _, _| {
            if let Some(current) = current.upgrade() {
                dismiss(&current);
            }
        }
    });
    cleanup_on_destroy(view, current.clone());
    let (view, state, model, selection) = (
        view.downgrade(),
        Rc::downgrade(state),
        model.downgrade(),
        selection.downgrade(),
    );
    move |anchor| {
        let (Some(view), Some(state), Some(model), Some(selection)) = (
            view.upgrade(),
            state.upgrade(),
            model.upgrade(),
            selection.upgrade(),
        ) else {
            return;
        };
        if !view.is_mapped() {
            return;
        }
        if current
            .borrow()
            .as_ref()
            .is_some_and(|popup| popup.is_visible())
        {
            return;
        }
        let popup = popup_for(&view, &current);
        show(&view, &state, &model, &selection, &popup, anchor);
    }
}

pub(crate) fn install(
    child: &gtk::Widget,
    item: &gtk::ListItem,
    model: &FileRowModel,
    browser: RowDragView,
) {
    let current = Rc::new(RefCell::new(None::<gtk::PopoverMenu>));
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    gesture.connect_pressed({
        let (child, item, model, current) = (
            child.downgrade(),
            item.downgrade(),
            model.downgrade(),
            current.clone(),
        );
        move |gesture, _, x, y| {
            let (Some(child), Some(item), Some(model)) =
                (child.upgrade(), item.upgrade(), model.upgrade())
            else {
                return;
            };
            let Some(state) = browser.borrow().upgrade() else {
                return;
            };
            let Some((primary, selection)) = selection(&child) else {
                return;
            };
            let position = item.position();
            {
                let browser = state.borrow();
                if Scope::observe(&browser, &model).is_none()
                    || selection.model().as_ref() != Some(model.upcast_ref())
                    || item.item() != model.item(position)
                    || position as usize >= browser.entries.len()
                {
                    return;
                }
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
            primary.grab_focus();
            if !selection.is_selected(position) {
                selection.select_item(position, true);
            }
            let popup = popup_for(&child, &current);
            show(
                &primary,
                &state,
                &model,
                &selection,
                &popup,
                gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1),
            );
        }
    });
    child.add_controller(gesture);
    item.connect_item_notify({
        let current = current.clone();
        move |_| dismiss(&current)
    });
    cleanup_on_destroy(child, current);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        process::Command,
        time::{Duration, Instant},
    };

    fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
        let mut found = vec![widget.clone()];
        let mut child = widget.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            found.extend(descendants(&widget));
        }
        found
    }

    #[track_caller]
    fn until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(6);
        while !ready() {
            assert!(Instant::now() < deadline, "native row context timed out");
            for _ in 0..16 {
                if !glib::MainContext::default().iteration(false) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    fn run(arguments: &[&str]) -> String {
        let output = Command::new("xdotool").args(arguments).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn mapped_menu(window: &gtk::Window) -> Option<gtk::PopoverMenu> {
        descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let menu = widget.downcast::<gtk::PopoverMenu>().ok()?;
                (menu.widget_name() == "jwm-files-row-menu" && menu.is_mapped()).then_some(menu)
            })
    }

    fn menu_has(model: &gio::MenuModel, label: &str, action: &str) -> bool {
        (0..model.n_items()).any(|index| {
            let attribute = |name| {
                model
                    .item_attribute_value(index, name, None)
                    .and_then(|value| value.get::<String>())
            };
            (attribute("label").as_deref() == Some(label)
                && attribute("action").as_deref() == Some(action))
                || model
                    .item_link(index, "section")
                    .is_some_and(|section| menu_has(&section, label, action))
        })
    }

    #[track_caller]
    fn click(window: &gtk::Window, id: &str, name: &str) {
        until(|| {
            descendants(window.upcast_ref()).iter().any(|widget| {
                widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                    label.is_mapped()
                        && label.text() == name
                        && label.allocated_width() > 8
                        && label.allocated_height() > 8
                })
            })
        });
        let label = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let label = widget.downcast::<gtk::Label>().ok()?;
                (label.is_mapped()
                    && label.text() == name
                    && label.allocated_width() > 8
                    && label.allocated_height() > 8)
                    .then_some(label)
            })
            .unwrap();
        let point = label
            .compute_point(window, &gtk::graphene::Point::new(4.0, 4.0))
            .unwrap();
        let mut ancestor = Some(label.clone().upcast::<gtk::Widget>());
        let mut label_path = Vec::new();
        while let Some(widget) = ancestor {
            label_path.push((
                widget.type_().name().to_string(),
                widget.widget_name().to_string(),
            ));
            ancestor = widget.parent();
        }
        let picked = window
            .pick(
                point.x().round() as f64,
                point.y().round() as f64,
                gtk::PickFlags::empty(),
            )
            .map(|widget| {
                (
                    widget.type_().name().to_string(),
                    widget.widget_name().to_string(),
                )
            });
        eprintln!(
            "row-menu click from {}: label {name:?} at ({}, {}), GTK hit {picked:?}, ancestry {label_path:?}",
            std::panic::Location::caller(),
            point.x(),
            point.y()
        );
        run(&["windowfocus", "--sync", id]);
        run(&[
            "mousemove",
            "--window",
            id,
            &(point.x().round() as i32).to_string(),
            &(point.y().round() as i32).to_string(),
        ]);
        run(&["click", "3"]);
        until(|| mapped_menu(window).is_some());
    }

    #[test]
    #[ignore = "requires private X11 display and xdotool"]
    fn archive_row_actions_refresh_list_and_round_trip_in_grid() {
        gtk::init().unwrap();
        let fixture = std::env::temp_dir().join(format!("jwm-extract-menu-{}", std::process::id()));
        fs::create_dir(&fixture).unwrap();
        let source = fixture.join("browse");
        fs::create_dir(&source).unwrap();
        fs::write(fixture.join("内容.txt"), b"archived contents").unwrap();
        let archive = source.join("样例.tar.gz");
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(&fixture)
                .arg("内容.txt")
                .status()
                .unwrap()
                .success()
        );
        fs::write(source.join("普通.txt"), b"plain text").unwrap();

        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.ArchiveAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let buffer = crate::copy_ui::CopyBuffer::default();
        crate::open_window(&app, &source, &fixture, &[], &buffer);
        let window = app.active_window().unwrap();
        until(|| window.is_mapped());
        let id = run(&[
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files · ",
        ]);
        let toggle = descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::ToggleButton>().ok())
            .find(|toggle| toggle.label().as_deref() == Some("图标"))
            .unwrap();
        let extract = "row.extract-archive";
        let extract_label = "解压到当前文件夹";
        for (icons, archive_name, output_name, marker, contents) in [
            (
                false,
                "样例.tar.gz",
                "样例",
                "内容.txt",
                b"archived contents".as_slice(),
            ),
            (
                true,
                "普通.txt.tar.gz",
                "普通.txt (2)",
                "普通.txt",
                b"plain text".as_slice(),
            ),
        ] {
            toggle.set_active(icons);
            click(&window, id.trim(), "普通.txt");
            let menu = mapped_menu(&window).unwrap();
            let model = menu.menu_model().unwrap();
            assert!(!menu_has(&model, extract_label, extract));
            assert!(menu_has(&model, "压缩为 .tar.gz", "row.create-tar-gz"));
            if icons {
                menu.activate_action("row.create-tar-gz", None).unwrap();
            } else {
                menu.popdown();
            }
            until(|| menu.menu_model().is_none());

            click(&window, id.trim(), archive_name);
            let menu = mapped_menu(&window).unwrap();
            assert!(menu_has(
                &menu.menu_model().unwrap(),
                extract_label,
                extract
            ));
            menu.activate_action(extract, None).unwrap();
            let directory_label = if icons {
                output_name.to_owned()
            } else {
                format!("▸ {output_name}")
            };
            until(|| {
                descendants(window.upcast_ref()).iter().any(|widget| {
                    widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                        label.is_mapped() && label.text() == directory_label.as_str()
                    })
                })
            });
            assert_eq!(
                fs::read(source.join(output_name).join(marker)).unwrap(),
                contents
            );
        }
        assert_eq!(fs::read(source.join("普通.txt")).unwrap(), b"plain text");
        window.close();
        fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    #[ignore = "requires private X11 display and xdotool"]
    fn native_secondary_click_preserves_groups_and_rejects_stale_actions() {
        gtk::init().unwrap();
        let fixture = PathBuf::from(format!("/tmp/jwm-row-menu-{}", std::process::id()));
        fs::create_dir(&fixture).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(fixture.join(name), name.as_bytes()).unwrap();
        }
        fs::create_dir(fixture.join("chosen-folder")).unwrap();
        fs::write(
            fixture.join("chosen-folder/context-tab-marker.txt"),
            b"exact directory tab payload",
        )
        .unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RowContextAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let buffer = crate::copy_ui::CopyBuffer::default();
        crate::open_window(&app, &fixture, &fixture, &[], &buffer);
        let window = app.active_window().unwrap();
        until(|| {
            window.is_mapped()
                && descendants(window.upcast_ref()).iter().any(|widget| {
                    widget
                        .downcast_ref::<gtk::Label>()
                        .is_some_and(|label| label.is_mapped() && label.text() == "c.txt")
                })
        });
        let selection = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                widget
                    .downcast::<gtk::ListView>()
                    .ok()?
                    .model()
                    .and_downcast::<gtk::MultiSelection>()
            })
            .unwrap();
        let model = selection.model().and_downcast::<FileRowModel>().unwrap();
        let rank = |name: &str| {
            (0..model.n_items())
                .find(|position| model.native_name_at(*position).as_deref() == Some(name.as_ref()))
                .unwrap()
        };
        let id = run(&[
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files · ",
        ])
        .lines()
        .next()
        .unwrap()
        .to_owned();
        assert!(
            !descendants(window.upcast_ref())
                .iter()
                .any(|widget| widget.widget_name() == "jwm-files-row-menu"),
            "menus are allocated on first use"
        );
        for mode in 0..3 {
            if mode == 1 {
                gtk::prelude::WidgetExt::activate_action(&window, "win.listing-details", None)
                    .unwrap();
            } else if mode == 2 {
                let toggle = descendants(window.upcast_ref())
                    .into_iter()
                    .find_map(|widget| {
                        let toggle = widget.downcast::<gtk::ToggleButton>().ok()?;
                        (toggle.label().as_deref() == Some("图标")).then_some(toggle)
                    })
                    .unwrap();
                toggle.set_active(true);
            }
            until(|| {
                descendants(window.upcast_ref()).iter().any(|widget| {
                    widget
                        .downcast_ref::<gtk::Label>()
                        .is_some_and(|label| label.is_mapped() && label.text() == "b.txt")
                })
            });
            selection.select_item(rank("a.txt"), true);
            selection.select_item(rank("b.txt"), false);
            if mode == 0 {
                gtk::prelude::WidgetExt::activate_action(&window, "win.comparison-pane", None)
                    .unwrap();
                until(|| {
                    descendants(window.upcast_ref()).into_iter().any(|widget| {
                        let Ok(list) = widget.downcast::<gtk::ListView>() else {
                            return false;
                        };
                        list.is_mapped()
                            && list.model().is_some_and(|model| {
                                model.is::<gtk::SingleSelection>() && model.n_items() == 4
                            })
                    })
                });
                let pane = descendants(window.upcast_ref())
                    .into_iter()
                    .find(|widget| widget.has_css_class(crate::comparison::FOCUS_CLASS))
                    .unwrap();
                let button = descendants(&pane)
                    .into_iter()
                    .find_map(|widget| {
                        let button = widget.downcast::<gtk::Button>().ok()?;
                        button.is_sensitive().then_some(button)
                    })
                    .unwrap();
                gtk::prelude::GtkWindowExt::set_focus(&window, Some(&button));
                assert!(crate::comparison::has_focus(&window));
            }
            click(&window, &id, "b.txt");
            assert_eq!(selection.selection().size(), 2);
            let mut menu = mapped_menu(&window).unwrap();
            assert!(menu_has(
                &menu.menu_model().unwrap(),
                "批量重命名…",
                "row.rename"
            ));
            assert!(menu_has(
                &menu.menu_model().unwrap(),
                "属性",
                "row.item-properties"
            ));
            assert!(menu_has(
                &menu.menu_model().unwrap(),
                "创建副本",
                "row.duplicate-file"
            ));
            assert!(!menu_has(
                &menu.menu_model().unwrap(),
                "在新标签页打开",
                "row.open-folder-in-tab"
            ));
            if mode == 0 {
                let selected = selection.selection().copy();
                assert!(menu.activate_action("row.item-properties", None).is_ok());
                let panels = || {
                    app.windows()
                        .into_iter()
                        .filter(|panel| {
                            panel.is_mapped()
                                && panel.title().as_deref() == Some("JWM Files · Properties")
                        })
                        .collect::<Vec<_>>()
                };
                until(|| panels().len() == 1);
                let panel = panels().pop().unwrap();
                let paths = descendants(panel.upcast_ref())
                    .into_iter()
                    .filter_map(|widget| {
                        let label = widget.downcast::<gtk::Label>().ok()?;
                        (label.widget_name() == "jwm-files-property-path")
                            .then(|| label.text().to_string())
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    paths,
                    ["a.txt", "b.txt"]
                        .map(|name| crate::trash_ui::display_path(fixture.join(name).as_os_str()))
                );
                assert!(selection.selection().equals(&selected));
                panel.close();
                until(|| panels().is_empty());
                until(|| menu.menu_model().is_none());
                click(&window, &id, "b.txt");
                menu = mapped_menu(&window).unwrap();
                assert!(selection.selection().equals(&selected));
            }
            assert!(menu.activate_action("row.copy-file", None).is_ok());
            until(|| mapped_menu(&window).is_none());
            assert_eq!(crate::copy_ui::clipboard_source_paths(&buffer).len(), 3);
            buffer.take();
            until(|| menu.menu_model().is_none());
            assert!(menu.activate_action("row.copy-file", None).is_err());
            click(&window, &id, "c.txt");
            assert_eq!(selection.selection().size(), 1);
            assert_eq!(selection.selection().minimum(), rank("c.txt"));
            let menu = mapped_menu(&window).unwrap();
            assert!(menu_has(
                &menu.menu_model().unwrap(),
                "创建副本",
                "row.duplicate-file"
            ));
            assert!(!menu_has(
                &menu.menu_model().unwrap(),
                "在新标签页打开",
                "row.open-folder-in-tab"
            ));
            selection.select_item(rank("a.txt"), true);
            assert!(menu.activate_action("row.copy-file", None).is_ok());
            until(|| mapped_menu(&window).is_none());
            assert!(
                buffer.borrow().is_none(),
                "a changed selection retires menu authority"
            );
            until(|| menu.menu_model().is_none());
            assert!(menu.activate_action("row.copy-file", None).is_err());
            let folder_label = if mode == 2 {
                "chosen-folder"
            } else {
                "▸ chosen-folder"
            };
            click(&window, &id, folder_label);
            let menu = mapped_menu(&window).unwrap();
            assert_eq!(selection.selection().size(), 1);
            assert_eq!(selection.selection().minimum(), rank("chosen-folder"));
            assert!(menu_has(
                &menu.menu_model().unwrap(),
                "创建副本",
                "row.duplicate-file"
            ));
            assert!(menu_has(
                &menu.menu_model().unwrap(),
                "在新标签页打开",
                "row.open-folder-in-tab"
            ));
            menu.popdown();
            until(|| menu.menu_model().is_none());
            selection.select_item(rank("a.txt"), false);
            click(&window, &id, folder_label);
            let menu = mapped_menu(&window).unwrap();
            assert_eq!(selection.selection().size(), 2);
            assert!(!menu_has(
                &menu.menu_model().unwrap(),
                "在新标签页打开",
                "row.open-folder-in-tab"
            ));
            menu.popdown();
            until(|| menu.menu_model().is_none());
            if mode == 0 {
                gtk::prelude::WidgetExt::activate_action(&window, "win.comparison-pane", None)
                    .unwrap();
            }
        }
        selection.select_item(rank("chosen-folder"), true);
        click(&window, &id, "chosen-folder");
        let menu = mapped_menu(&window).unwrap();
        assert!(menu.activate_action("row.open-folder-in-tab", None).is_ok());
        let target = fixture.join("chosen-folder");
        let target_title = crate::browser_title(target.as_os_str());
        until(|| {
            window.title().as_deref() == Some(target_title.as_str())
                && model.n_items() == 1
                && model.native_name_at(0).as_deref()
                    == Some(std::ffi::OsStr::new("context-tab-marker.txt"))
                && descendants(window.upcast_ref()).iter().any(|widget| {
                    widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                        label.is_mapped() && label.text() == "context-tab-marker.txt"
                    })
                })
        });
        gtk::prelude::WidgetExt::activate_action(&window, "win.previous-tab", None).unwrap();
        let source_title = crate::browser_title(fixture.as_os_str());
        until(|| {
            window.title().as_deref() == Some(source_title.as_str())
                && model.n_items() == 4
                && selection.selection().size() == 1
                && model
                    .native_name_at(selection.selection().minimum())
                    .as_deref()
                    == Some(std::ffi::OsStr::new("chosen-folder"))
        });
        window.close();
        drop(window);
        fs::remove_dir_all(fixture).unwrap();
        println!(
            "GTK4 context menu: native right clicks preserve groups and open the exact folder in a new tab"
        );
    }
}
