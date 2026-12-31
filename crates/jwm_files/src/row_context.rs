//! Context actions are bound to the committed directory and selection.
use crate::{
    context_scope::Scope,
    drop_copy_ui::{FolderRowTargets, RowDragView},
    row_model::FileRowModel,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::FileKind;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

fn clear(popup: &gtk::PopoverMenu) {
    clear_group(popup, "row");
}

fn clear_group(popup: &gtk::PopoverMenu, group: &str) {
    popup.set_menu_model(None::<&gio::Menu>);
    popup.insert_action_group(group, None::<&gio::SimpleActionGroup>);
}

fn popup_for(
    child: &gtk::Widget,
    current: &RefCell<Option<gtk::PopoverMenu>>,
    model: &FileRowModel,
) -> gtk::PopoverMenu {
    if let Some(popup) = current.borrow().as_ref() {
        return popup.clone();
    }
    let popup = context_popup(child, current, "jwm-files-row-menu", "row");
    // A watched update can keep this row bound while retiring its scope.
    // Install one listener per realized popup and detach it with the popup.
    model.connect_closure(
        "items-changed",
        false,
        glib::closure_local!(
            #[watch]
            popup,
            move |_: FileRowModel, _: u32, _: u32, _: u32| {
                popup.popdown();
                clear(popup);
            }
        ),
    );
    popup
}

/// Keep one native surface parented until the owner is destroyed. GTK can
/// still request pointer motion on the closed surface during the next layout.
pub(super) fn context_popup(
    child: &gtk::Widget,
    current: &RefCell<Option<gtk::PopoverMenu>>,
    name: &str,
    group: &'static str,
) -> gtk::PopoverMenu {
    if let Some(popup) = current.borrow().as_ref() {
        return popup.clone();
    }
    let popup = jwm_content_ui::menu::from_model(None::<&gio::Menu>);
    popup.set_parent(child);
    popup.set_widget_name(name);
    popup.connect_closed(move |popup| {
        let weak = popup.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(popup) = weak.upgrade()
                && !popup.is_visible()
            {
                clear_group(&popup, group);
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

struct MenuAnchor {
    point: gtk::gdk::Rectangle,
    position: Option<u32>,
}

struct PointerAnchor {
    live: Cell<bool>,
    check: Box<dyn Fn() -> bool>,
}

fn show_anchored(
    primary: &gtk::Widget,
    state: &crate::Shared,
    model: &FileRowModel,
    selection: &gtk::MultiSelection,
    popup: &gtk::PopoverMenu,
    anchor: MenuAnchor,
    pointer: Option<Rc<PointerAnchor>>,
) {
    let previous = selection.selection().copy();
    let replace_selection = anchor
        .position
        .filter(|position| !previous.contains(*position));
    let selected = replace_selection
        .map(|position| gtk::Bitset::new_range(position, 1))
        .unwrap_or_else(|| previous.clone());
    let (scope, kind, knowledge_text, can_duplicate, can_open_tabs, archive_actions) = {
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
            crate::knowledge_ui::supports_source(
                &browser.entries[selected.minimum() as usize].name,
            ),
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
    let clipboard = primary.clipboard();
    let cut = crate::system_transfer::owned_cut(&clipboard);
    if crate::system_transfer::has_files(&clipboard) {
        let folder = gio::Menu::new();
        let label = if cut == Some(true) {
            "移动到当前目录"
        } else {
            "粘贴到当前目录"
        };
        names.push("paste-file");
        folder.append(Some(label), Some("row.paste-file"));
        sections.push(folder);
    }
    let open = gio::Menu::new();
    if single {
        names.extend(["open-selection", "rename"]);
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
    if single && kind == FileKind::Regular && knowledge_text {
        names.push("knowledge-add-file");
        open.append(Some("加入集合…"), Some("row.knowledge-add-file"));
    }
    if single && kind == FileKind::Directory {
        names.push("knowledge-add-folder");
        open.append(Some("加入知识空间…"), Some("row.knowledge-add-folder"));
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
        if kind != FileKind::Other {
            names.push("new-symlink");
            item.append(Some("创建符号链接…"), Some("row.new-symlink"));
        }
        names.push("select-same-kind");
        item.append(Some("选择同类型/扩展名"), Some("row.select-same-kind"));
    }
    if selected.size() <= jwm_file_core::COPY_BATCH_LIMIT as u64 {
        names.push("copy-item-path");
        item.append(Some("复制完整路径"), Some("row.copy-item-path"));
        names.push("copy-item-name");
        item.append(Some("复制名称"), Some("row.copy-item-name"));
        names.push("copy-terminal-arguments");
        item.append(Some("复制为终端参数"), Some("row.copy-terminal-arguments"));
    }
    if can_duplicate {
        names.push("duplicate-file");
        item.append(Some("创建副本"), Some("row.duplicate-file"));
    }
    crate::file_tags::append_tag_submenu(&item);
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
        let (scope, previous, pointer) = (scope.clone(), previous.clone(), pointer.clone());
        action.connect_activate(move |action, _| {
            let Some(popup) = popup.upgrade() else {
                return;
            };
            // Capture pointer authority before popdown retires its transient
            // anchor. A retained action cannot be used again after dismissal.
            let anchored = pointer
                .as_ref()
                .is_none_or(|anchor| anchor.live.replace(false) && (anchor.check)());
            if !anchored {
                return;
            }
            popup.popdown();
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
                    && previous.equals(&selection.selection())
                    && selection.model().as_ref() == Some(model.upcast_ref())
            };
            if !current || !pointer.as_ref().is_none_or(|anchor| (anchor.check)()) {
                return;
            }
            if name == "paste-file" {
                // A menu opened for a copy must never consume a newer local cut.
                if crate::system_transfer::owned_cut(&primary.clipboard()) != cut {
                    return;
                }
            } else if let Some(position) = replace_selection {
                selection.select_item(position, true);
            }
            let _ = primary.activate_action(&format!("win.{}", action.name()), None);
        });
        actions.add_action(&action);
    }
    for section in sections {
        menu.append_section(None, &section);
    }
    popup.insert_action_group("row", Some(&actions));
    popup.set_menu_model(Some(&menu));
    popup.set_pointing_to(Some(&anchor.point));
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
        let popup = popup_for(&view, &current, &model);
        show_anchored(
            &view,
            &state,
            &model,
            &selection,
            &popup,
            MenuAnchor {
                point: anchor,
                position: None,
            },
            None,
        );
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
            let popup = popup_for(&child, &current, &model);
            show_anchored(
                &primary,
                &state,
                &model,
                &selection,
                &popup,
                MenuAnchor {
                    point: gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1),
                    position: Some(position),
                },
                None,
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

struct GridAnchorWatch {
    item: glib::WeakRef<gtk::ListItem>,
    child: glib::WeakRef<gtk::Widget>,
    item_notify: glib::SignalHandlerId,
    position_notify: glib::SignalHandlerId,
    unmap: glib::SignalHandlerId,
    authority: Rc<PointerAnchor>,
}

impl GridAnchorWatch {
    fn disconnect(self) {
        self.authority.live.set(false);
        if let Some(item) = self.item.upgrade() {
            item.disconnect(self.item_notify);
            item.disconnect(self.position_notify);
        }
        if let Some(child) = self.child.upgrade() {
            child.disconnect(self.unmap);
        }
    }
}

type GridMenu = Rc<RefCell<Option<gtk::PopoverMenu>>>;
type GridWatch = Rc<RefCell<Option<GridAnchorWatch>>>;

fn grid_menu_host(view: &gtk::GridView) -> Option<gtk::Widget> {
    let mut ancestor = view.parent();
    while let Some(parent) = ancestor {
        // Layout managers present native popover children during allocation.
        // Use an ancestor that outlives the grid's recycled tile widgets.
        if parent.layout_manager().is_some() {
            return Some(parent);
        }
        ancestor = parent.parent();
    }
    None
}

fn retire_grid_menu(current: &GridMenu, watch: &GridWatch, popdown: bool) {
    let previous = watch.take();
    if let Some(previous) = previous {
        previous.disconnect();
    }
    let popup = current.borrow().clone();
    if let Some(popup) = popup {
        if popdown {
            popup.popdown();
        }
        // A synchronous close observer may already have opened another anchor.
        if watch.borrow().is_some() {
            return;
        }
        clear(&popup);
        // Keep the native surface realized between anchors. GTK 4.14 can still
        // inspect the closed popup's pointer-focus surface during window layout.
    }
}

/// One pointer controller and one lazy menu on a stable layout host for the grid.
/// The registry maps only exact, currently bound tile children to list items.
pub(crate) fn install_grid(
    view: &gtk::GridView,
    model: &FileRowModel,
    browser: RowDragView,
    rows: Rc<FolderRowTargets>,
) {
    let current: GridMenu = Rc::new(RefCell::new(None));
    let watch: GridWatch = Rc::new(RefCell::new(None));
    view.connect_unmap({
        let (current, watch) = (current.clone(), watch.clone());
        move |_| retire_grid_menu(&current, &watch, true)
    });
    view.connect_model_notify({
        let (current, watch) = (current.clone(), watch.clone());
        move |_| retire_grid_menu(&current, &watch, true)
    });
    model.connect_items_changed({
        let (current, watch) = (Rc::downgrade(&current), Rc::downgrade(&watch));
        move |_, _, _, _| {
            if let (Some(current), Some(watch)) = (current.upgrade(), watch.upgrade()) {
                retire_grid_menu(&current, &watch, true);
            }
        }
    });
    view.connect_destroy({
        let (current, watch) = (current.clone(), watch.clone());
        move |_| {
            retire_grid_menu(&current, &watch, true);
            let popup = current.take();
            if let Some(popup) = popup
                && popup.parent().is_some()
            {
                popup.unparent();
            }
        }
    });
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    gesture.connect_pressed({
        let (view, model) = (view.downgrade(), model.downgrade());
        move |gesture, _, x, y| {
            let (Some(view), Some(model), Some(state)) =
                (view.upgrade(), model.upgrade(), browser.borrow().upgrade())
            else {
                return;
            };
            let Some(selection) = view.model().and_downcast::<gtk::MultiSelection>() else {
                return;
            };
            let Some(item) = rows.at(view.upcast_ref(), x, y) else {
                return;
            };
            let (Some(child), Some(bound)) = (item.child(), item.item()) else {
                return;
            };
            let position = item.position();
            let scope = {
                let browser = state.borrow();
                let Some(scope) = Scope::observe(&browser, &model) else {
                    return;
                };
                if !view.is_mapped()
                    || !child.is_mapped()
                    || selection.model().as_ref() != Some(model.upcast_ref())
                    || model.item(position).as_ref() != Some(&bound)
                    || position as usize >= browser.entries.len()
                {
                    return;
                }
                Rc::new(scope)
            };
            let authority = Rc::new(PointerAnchor {
                live: Cell::new(true),
                check: Box::new({
                    let (view, model, state, selection, item, child, bound) = (
                        view.downgrade(),
                        model.downgrade(),
                        Rc::downgrade(&state),
                        selection.downgrade(),
                        item.downgrade(),
                        child.downgrade(),
                        bound.downgrade(),
                    );
                    move || {
                        let (
                            Some(view),
                            Some(model),
                            Some(state),
                            Some(selection),
                            Some(item),
                            Some(child),
                            Some(bound),
                        ) = (
                            view.upgrade(),
                            model.upgrade(),
                            state.upgrade(),
                            selection.upgrade(),
                            item.upgrade(),
                            child.upgrade(),
                            bound.upgrade(),
                        )
                        else {
                            return false;
                        };
                        view.is_mapped()
                            && child.is_mapped()
                            && child.is_ancestor(&view)
                            && view.model().as_ref() == Some(selection.upcast_ref())
                            && selection.model().as_ref() == Some(model.upcast_ref())
                            && item.position() == position
                            && item.child().as_ref() == Some(&child)
                            && item.item().as_ref() == Some(&bound)
                            && model.item(position).as_ref() == Some(&bound)
                            && Scope::observe(&state.borrow(), &model)
                                .is_some_and(|current| scope.matches(&current))
                    }
                }),
            });
            gesture.set_state(gtk::EventSequenceState::Claimed);
            retire_grid_menu(&current, &watch, true);
            view.grab_focus();
            if !(authority.check)() {
                return;
            }
            let existing = current.borrow().clone();
            let host = match &existing {
                Some(popup) => popup.parent(),
                None => grid_menu_host(&view),
            };
            let Some(host) = host else {
                return;
            };
            let Some(point) =
                view.compute_point(&host, &gtk::graphene::Point::new(x as f32, y as f32))
            else {
                return;
            };
            let popup = if let Some(popup) = existing {
                popup
            } else {
                let popup = jwm_content_ui::menu::from_model(None::<&gio::Menu>);
                popup.set_parent(&host);
                popup.set_widget_name("jwm-files-row-menu");
                popup.connect_closed({
                    let (current, watch) = (Rc::downgrade(&current), Rc::downgrade(&watch));
                    move |popup| {
                        let expected = watch.upgrade().and_then(|watch| {
                            watch
                                .borrow()
                                .as_ref()
                                .map(|anchor| anchor.authority.clone())
                        });
                        // GTK can close the menu just before activating its item.
                        // Retire this anchor after that signal has unwound.
                        let popup = popup.downgrade();
                        let (current, watch) = (current.clone(), watch.clone());
                        glib::idle_add_local_once(move || {
                            let (Some(popup), Some(current), Some(watch)) =
                                (popup.upgrade(), current.upgrade(), watch.upgrade())
                            else {
                                return;
                            };
                            let same = match (expected.as_ref(), watch.borrow().as_ref()) {
                                (Some(expected), Some(active)) => {
                                    Rc::ptr_eq(expected, &active.authority)
                                }
                                (None, None) => true,
                                _ => false,
                            };
                            if same && !popup.is_visible() {
                                retire_grid_menu(&current, &watch, false);
                            }
                        });
                    }
                });
                current.replace(Some(popup.clone()));
                popup
            };
            if !(authority.check)() {
                retire_grid_menu(&current, &watch, true);
                return;
            }
            let dismiss = {
                let (current, watch) = (Rc::downgrade(&current), Rc::downgrade(&watch));
                move || {
                    if let (Some(current), Some(watch)) = (current.upgrade(), watch.upgrade()) {
                        retire_grid_menu(&current, &watch, true);
                    }
                }
            };
            let item_notify = item.connect_item_notify({
                let dismiss = dismiss.clone();
                move |_| dismiss()
            });
            let position_notify = item.connect_notify_local(Some("position"), {
                let dismiss = dismiss.clone();
                move |_, _| dismiss()
            });
            let unmap = child.connect_unmap({
                let dismiss = dismiss.clone();
                move |_| dismiss()
            });
            watch.replace(Some(GridAnchorWatch {
                item: item.downgrade(),
                child: child.downgrade(),
                item_notify,
                position_notify,
                unmap,
                authority: authority.clone(),
            }));
            show_anchored(
                view.upcast_ref(),
                &state,
                &model,
                &selection,
                &popup,
                MenuAnchor {
                    point: gtk::gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1),
                    position: Some(position),
                },
                Some(authority),
            );
            if popup.menu_model().is_none() {
                retire_grid_menu(&current, &watch, true);
            }
        }
    });
    view.add_controller(gesture);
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
        // GTK map flags can change before the server consumes hide/destroy.
        // Finish that connection's requests before xdotool sends new input.
        gtk::prelude::WidgetExt::display(window).sync();
        run(&["windowfocus", "--sync", id]);
        eprintln!("native row context: locating primary row {name:?}");
        let mut pointer = None;
        until(|| {
            if !window.is_active() {
                return false;
            }
            let Some(view) = descendants(window.upcast_ref()).into_iter().find(|widget| {
                matches!(
                    widget.widget_name().as_str(),
                    "jwm-files-list" | "jwm-files-grid"
                ) && widget.is_mapped()
            }) else {
                return false;
            };
            pointer = descendants(&view).into_iter().find_map(|widget| {
                let label = widget.downcast::<gtk::Label>().ok()?;
                // The comparison pane can contain the same filename.
                if !label.is_mapped()
                    || label.text() != name
                    || super::selection(label.upcast_ref()).is_none()
                    || !crate::visible_in_file_view(label.upcast_ref(), &view)
                {
                    return None;
                }
                let bounds = label.compute_bounds(window)?;
                if bounds.width() <= 8.0 || bounds.height() <= 8.0 {
                    return None;
                }
                let x = f64::from(bounds.x() + bounds.width() / 2.0);
                let y = f64::from(bounds.y() + bounds.height() / 2.0);
                if window.pick(x, y, gtk::PickFlags::DEFAULT).as_ref()
                    != Some(label.upcast_ref::<gtk::Widget>())
                {
                    return None;
                }
                // XTest addresses the native surface, not GtkWindow widgets.
                let (tx, ty) = window.surface_transform();
                let point = ((x - tx).round() as i32, (y - ty).round() as i32);
                eprintln!(
                    "native row context target {name:?}: bounds={bounds:?}, \
                         surface_transform=({tx}, {ty}), surface_point={point:?}"
                );
                Some(point)
            });
            pointer.is_some()
        });
        let (x, y) = pointer.unwrap();
        run(&["mousemove", "--window", id, &x.to_string(), &y.to_string()]);
        run(&["click", "3"]);
        until(|| mapped_menu(window).is_some());
    }

    fn click_menu_item(window: &gtk::Window, menu: &gtk::PopoverMenu, text: &str) {
        use glib::translate::ToGlibPtr;
        unsafe extern "C" {
            fn gdk_x11_surface_get_xid(surface: *mut gtk::gdk::ffi::GdkSurface) -> libc::c_ulong;
        }
        assert_eq!(
            gtk::prelude::WidgetExt::display(window).type_().name(),
            "GdkX11Display"
        );
        let mut point = None;
        until(|| {
            point = descendants(menu.upcast_ref())
                .into_iter()
                .find_map(|widget| {
                    let label = widget.downcast::<gtk::Label>().ok()?;
                    if !label.is_mapped() || label.text() != text {
                        return None;
                    }
                    let bounds = label.compute_bounds(menu)?;
                    if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
                        return None;
                    }
                    let (tx, ty) = menu.surface_transform();
                    Some((
                        (f64::from(bounds.x() + bounds.width() / 2.0) - tx).round() as i32,
                        (f64::from(bounds.y() + bounds.height() / 2.0) - ty).round() as i32,
                    ))
                });
            point.is_some()
        });
        gtk::prelude::WidgetExt::display(window).sync();
        let (x, y) = point.unwrap();
        // A popover has its own native surface. Window-relative widget bounds
        // can disagree with its final X11 position while the popup is presented.
        let surface = menu.surface().unwrap();
        // SAFETY: the display guard above ensures this live GDK surface uses X11.
        let popup_id = unsafe { gdk_x11_surface_get_xid(surface.to_glib_none().0) }.to_string();
        run(&[
            "mousemove",
            "--window",
            &popup_id,
            &x.to_string(),
            &y.to_string(),
        ]);
        run(&["click", "1"]);
        until(|| !menu.is_mapped());
    }

    #[test]
    #[ignore = "requires private X11 display and xdotool"]
    fn archive_row_actions_refresh_list_and_round_trip_in_grid() {
        use std::os::unix::fs::DirBuilderExt;
        gtk::init().unwrap();
        // Native clicks use the allocated popup geometry after mapping.
        gtk::Settings::default()
            .unwrap()
            .set_gtk_enable_animations(false);
        let fixture = std::env::temp_dir().join(format!("jwm-extract-menu-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&fixture).unwrap();
        let state = fixture.join("state");
        fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
        let source = fixture.join("browse");
        fs::DirBuilder::new().mode(0o700).create(&source).unwrap();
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
        let buffer = crate::copy_ui::ClipboardState::with_operations(
            crate::copy_operations::Client::for_profile(&fixture, Some(state)),
        );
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
            click_menu_item(&window, &menu, extract_label);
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
        // Exercise a ZIP which was selected before opening its pointer menu.
        click(&window, id.trim(), "普通.txt");
        let menu = mapped_menu(&window).unwrap();
        click_menu_item(&window, &menu, "压缩为 .zip");
        until(|| source.join("普通.txt.zip").is_file());
        let view = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::GridView>().ok())
            .unwrap();
        let selection = view.model().and_downcast::<gtk::MultiSelection>().unwrap();
        let model = selection.model().and_downcast::<FileRowModel>().unwrap();
        let mut zip = None;
        until(|| {
            zip = (0..model.n_items()).find(|position| {
                model.native_name_at(*position).as_deref()
                    == Some(std::ffi::OsStr::new("普通.txt.zip"))
            });
            zip.is_some()
        });
        selection.select_item(zip.unwrap(), true);
        click(&window, id.trim(), "普通.txt.zip");
        let menu = mapped_menu(&window).unwrap();
        click_menu_item(&window, &menu, extract_label);
        until(|| source.join("普通.txt (3)/普通.txt").is_file());
        assert_eq!(
            fs::read(source.join("普通.txt (3)/普通.txt")).unwrap(),
            b"plain text"
        );
        assert_eq!(fs::read(source.join("普通.txt")).unwrap(), b"plain text");
        window.close();
        fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    #[ignore = "requires JWM_FILES_ROW_MENU_PRIVATE_DISPLAY on private X11 and xdotool"]
    fn native_watched_splice_retires_a_retained_list_menu() {
        assert_eq!(
            std::env::var("JWM_FILES_ROW_MENU_PRIVATE_DISPLAY").expect("private display"),
            std::env::var("DISPLAY").unwrap()
        );
        gtk::init().unwrap();
        let fixture =
            std::env::temp_dir().join(format!("jwm-retained-row-menu-{}", std::process::id()));
        fs::create_dir(&fixture).unwrap();
        let count = crate::row_model::MAX_COMBINED_CHANGE as u32 + 2;
        fs::write(fixture.join("first.txt"), b"first").unwrap();
        for index in 1..count {
            fs::File::create_new(fixture.join(format!("middle-{index}"))).unwrap();
        }
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RetainedRowMenu")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let buffer = crate::copy_ui::CopyBuffer::default();
        crate::open_window(&app, &fixture, &fixture, &[], &buffer);
        let window = app.active_window().unwrap();
        let list = descendants(window.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == "jwm-files-list")
            .unwrap()
            .downcast::<gtk::ListView>()
            .unwrap();
        let rows = list
            .model()
            .and_downcast::<gtk::MultiSelection>()
            .unwrap()
            .model()
            .and_downcast::<FileRowModel>()
            .unwrap();
        until(|| list.is_mapped() && rows.n_items() == count);
        let retained = rows.item(0).unwrap();
        let id = run(&[
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files · ",
        ]);
        assert_eq!(id.lines().count(), 1);
        click(&window, id.trim(), "first.txt");
        let menu = mapped_menu(&window).unwrap();
        fs::File::create_new(fixture.join("z-last")).unwrap();
        until(|| rows.n_items() == count + 1);
        assert_eq!(rows.item(0), Some(retained));
        until(|| !menu.is_mapped() && menu.menu_model().is_none());
        assert!(menu.activate_action("row.copy-file", None).is_err());
        assert!(buffer.borrow().is_none());
        click(&window, id.trim(), "first.txt");
        let menu = mapped_menu(&window).unwrap();
        menu.activate_action("row.copy-file", None).unwrap();
        until(|| buffer.borrow().is_some());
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
                            && list.widget_name() == "jwm-files-comparison-list"
                            && list.model().is_some_and(|model| {
                                model.is::<gtk::MultiSelection>() && model.n_items() == 4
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
            let group = selection.selection().copy();
            click(&window, &id, "c.txt");
            assert!(selection.selection().equals(&group));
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
            assert_eq!(selection.selection().minimum(), rank("a.txt"));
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
            selection.select_item(rank("chosen-folder"), false);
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
