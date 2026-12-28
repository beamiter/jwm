use crate::{
    RevealWidget,
    drop_copy_ui::{FolderRowTargets, RowDragView},
    row_model::{FileRowModel, RowPresentation},
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{DirectoryOrder, FileKind, FilesViewPreferencePatch};
use std::{
    rc::Rc,
    time::{SystemTime, UNIX_EPOCH},
};

const ORDER_ACTION: &str = "listing-order";
const DETAILS_ACTION: &str = "listing-details";
const KIND_CHARS: i32 = 12;
const SIZE_CHARS: i32 = 12;
const TIME_CHARS: i32 = 20;
const ORDERS: [(DirectoryOrder, &str, &str); 6] = [
    (DirectoryOrder::NameAscending, "name-asc", "名称（升序）"),
    (DirectoryOrder::NameDescending, "name-desc", "名称（降序）"),
    (
        DirectoryOrder::SizeAscending,
        "size-asc",
        "大小（从小到大）",
    ),
    (
        DirectoryOrder::SizeDescending,
        "size-desc",
        "大小（从大到小）",
    ),
    (
        DirectoryOrder::ModifiedAscending,
        "modified-asc",
        "修改时间（最早优先）",
    ),
    (
        DirectoryOrder::ModifiedDescending,
        "modified-desc",
        "修改时间（最新优先）",
    ),
];

pub(crate) fn append_menu(menu: &gio::Menu) {
    let sorting = gio::Menu::new();
    for (_, value, title) in ORDERS {
        let item = gio::MenuItem::new(Some(title), None);
        item.set_action_and_target_value(Some("win.listing-order"), Some(&value.to_variant()));
        sorting.append_item(&item);
    }
    menu.append_submenu(Some("排序方式"), &sorting);
    menu.append(Some("显示大小和修改时间"), Some("win.listing-details"));
}

pub(crate) fn install_order(
    window: &gtk::ApplicationWindow,
    change: impl Fn(DirectoryOrder) -> bool + 'static,
) -> gio::SimpleAction {
    let action = gio::SimpleAction::new_stateful(
        ORDER_ACTION,
        Some(glib::VariantTy::STRING),
        &ORDERS[0].1.to_variant(),
    );
    action.connect_activate(move |action, parameter| {
        if let Some(value) = parameter.and_then(glib::Variant::str)
            && let Some((order, ..)) = ORDERS.iter().find(|(_, key, _)| *key == value)
            && change(*order)
        {
            action.set_state(&value.to_variant());
        }
    });
    window.add_action(&action);
    action
}

pub(crate) fn sync_order(action: &gio::SimpleAction, order: DirectoryOrder) {
    action.set_state(&order_key(order).to_variant());
}

fn order_key(order: DirectoryOrder) -> &'static str {
    ORDERS
        .iter()
        .find(|(candidate, _, _)| *candidate == order)
        .expect("every directory order has an action key")
        .1
}

pub(crate) fn install_details(
    window: &gtk::ApplicationWindow,
    list: &gtk::ListView,
    headings: &gtk::Box,
    compact: gtk::SignalListItemFactory,
    detailed: gtk::SignalListItemFactory,
    icons: &gtk::ToggleButton,
    initial_details: bool,
) -> gio::SimpleAction {
    headings.set_visible(initial_details);
    let action =
        gio::SimpleAction::new_stateful(DETAILS_ACTION, None, &initial_details.to_variant());
    let app = window.application().map(|app| app.downgrade());
    let (list, headings, icons) = (list.downgrade(), headings.downgrade(), icons.downgrade());
    action.connect_activate(move |action, _| {
        let (Some(list), Some(headings), Some(icons)) =
            (list.upgrade(), headings.upgrade(), icons.upgrade())
        else {
            return;
        };
        let show = !action
            .state()
            .and_then(|value| value.get::<bool>())
            .unwrap_or_default();
        list.set_factory(Some(if show { &detailed } else { &compact }));
        headings.set_visible(show);
        if show {
            icons.set_active(false);
        }
        action.set_state(&show.to_variant());
        if let Some(app) = app.as_ref().and_then(glib::WeakRef::upgrade) {
            crate::view_preferences::remember(
                &app,
                FilesViewPreferencePatch {
                    details: Some(show),
                    icons: show.then_some(false),
                    ..Default::default()
                },
            );
        }
    });
    window.add_action(&action);
    action
}

fn column(width: i32, align: f32) -> gtk::Label {
    gtk::Label::builder()
        .width_chars(width)
        .max_width_chars(width)
        .xalign(align)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build()
}

fn columns(name: &gtk::Widget, size: &gtk::Widget, time: &gtk::Widget) -> gtk::Box {
    let columns = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    time.set_margin_end(8);
    name.set_hexpand(true);
    columns.append(name);
    columns.append(size);
    columns.append(time);
    columns
}

fn local_columns(
    name: &gtk::Widget,
    size: &gtk::Widget,
    time: &gtk::Widget,
    kind: &gtk::Widget,
    tags: Option<&gtk::Widget>,
) -> gtk::Box {
    let columns = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    kind.set_margin_end(8);
    name.set_hexpand(true);
    columns.append(name);
    columns.append(size);
    columns.append(time);
    columns.append(kind);
    if let Some(tags) = tags {
        tags.set_margin_end(6);
        columns.append(tags);
    }
    columns
}

pub(super) fn detail_row(name: &gtk::Label) -> gtk::Box {
    let size = column(SIZE_CHARS, 1.0);
    let time = column(TIME_CHARS, 0.0);
    size.add_css_class("dim-label");
    size.add_css_class("jwm-numeric");
    time.add_css_class("dim-label");
    time.add_css_class("jwm-numeric");
    columns(name.upcast_ref(), size.upcast_ref(), time.upcast_ref())
}

fn local_detail_row(name: &gtk::Label, tags: &gtk::Box) -> gtk::Box {
    let size = column(SIZE_CHARS, 1.0);
    let time = column(TIME_CHARS, 0.0);
    let kind = column(KIND_CHARS, 0.5);
    size.add_css_class("dim-label");
    size.add_css_class("jwm-numeric");
    time.add_css_class("dim-label");
    time.add_css_class("jwm-numeric");
    kind.add_css_class("jwm-kind-badge");
    kind.set_valign(gtk::Align::Center);
    local_columns(
        name.upcast_ref(),
        size.upcast_ref(),
        time.upcast_ref(),
        kind.upcast_ref(),
        Some(tags.upcast_ref()),
    )
}

pub(crate) fn file_kind_label(kind: FileKind, path: &std::path::Path) -> String {
    match kind {
        FileKind::Directory => "文件夹".into(),
        FileKind::Symlink => "符号链接".into(),
        FileKind::Other => "特殊文件".into(),
        FileKind::Regular => {
            let ext = path
                .extension()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            match ext.as_str() {
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "heic" | "svg" | "bmp" => {
                    format!("{} 图片", ext.to_ascii_uppercase())
                }
                "mp4" | "mkv" | "mov" | "webm" | "avi" => {
                    format!("{} 视频", ext.to_ascii_uppercase())
                }
                "mp3" | "flac" | "wav" | "ogg" | "opus" | "m4a" => {
                    format!("{} 音频", ext.to_ascii_uppercase())
                }
                "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "zst" => {
                    format!("{} 归档", ext.to_ascii_uppercase())
                }
                "md" | "markdown" => "Markdown".into(),
                "pdf" => "PDF 文档".into(),
                "rs" => "Rust 源码".into(),
                "py" => "Python".into(),
                "js" | "jsx" => "JavaScript".into(),
                "ts" | "tsx" => "TypeScript".into(),
                "json" => "JSON".into(),
                "toml" | "yaml" | "yml" => format!("{} 配置", ext.to_ascii_uppercase()),
                "txt" | "log" => "文本文档".into(),
                "" => "普通文件".into(),
                other if other.len() <= 8 => format!("{} 文件", other.to_ascii_uppercase()),
                _ => "普通文件".into(),
            }
        }
    }
}

struct SortHeading {
    button: gtk::Button,
    arrow: gtk::Image,
    ascending: DirectoryOrder,
    descending: DirectoryOrder,
    first: DirectoryOrder,
    title: &'static str,
}

impl SortHeading {
    fn new(
        title: &'static str,
        widget_name: &str,
        ascending: DirectoryOrder,
        descending: DirectoryOrder,
        first: DirectoryOrder,
        align: gtk::Align,
    ) -> Self {
        let button = gtk::Button::new();
        button.add_css_class("flat");
        button.set_widget_name(widget_name);
        let layout = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        layout.set_halign(align);
        let label = gtk::Label::new(Some(title));
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.add_css_class("heading");
        let arrow = gtk::Image::from_icon_name("pan-up-symbolic");
        arrow.set_pixel_size(14);
        arrow.set_widget_name("jwm-files-sort-direction");
        arrow.set_opacity(0.0);
        layout.append(&label);
        layout.append(&arrow);
        button.set_child(Some(&layout));
        Self {
            button,
            arrow,
            ascending,
            descending,
            first,
            title,
        }
    }

    fn bind(&self, action: &gio::SimpleAction) {
        let (ascending, descending, first, title) =
            (self.ascending, self.descending, self.first, self.title);
        self.button.connect_clicked({
            let action = action.downgrade();
            move |_| {
                let Some(action) = action.upgrade() else {
                    return;
                };
                let state = action.state();
                let next = match state.as_ref().and_then(glib::Variant::str) {
                    Some(key) if key == order_key(ascending) => descending,
                    Some(key) if key == order_key(descending) => ascending,
                    _ => first,
                };
                action.activate(Some(&order_key(next).to_variant()));
            }
        });
        let sync = {
            let (button, arrow) = (self.button.downgrade(), self.arrow.downgrade());
            move |action: &gio::SimpleAction| {
                let (Some(button), Some(arrow)) = (button.upgrade(), arrow.upgrade()) else {
                    return;
                };
                let state = action.state();
                let (active, icon, hint) = match state.as_ref().and_then(glib::Variant::str) {
                    Some(key) if key == order_key(ascending) => {
                        (true, "pan-up-symbolic", format!("{title} · 升序"))
                    }
                    Some(key) if key == order_key(descending) => {
                        (true, "pan-down-symbolic", format!("{title} · 降序"))
                    }
                    _ => (false, "pan-up-symbolic", format!("按{title}排序")),
                };
                arrow.set_icon_name(Some(icon));
                arrow.set_opacity(if active { 1.0 } else { 0.0 });
                if active {
                    button.add_css_class("jwm-sort-active");
                } else {
                    button.remove_css_class("jwm-sort-active");
                }
                button.set_tooltip_text(Some(&hint));
            }
        };
        sync(action);
        action.connect_state_notify(sync);
    }

    fn slot(&self, width: i32) -> gtk::Overlay {
        let slot = gtk::Overlay::new();
        let measure = column(width, 0.0);
        measure.set_can_target(false);
        slot.set_child(Some(&measure));
        slot.add_overlay(&self.button);
        // The sort control occupies the same slot as the painted data cells.
        slot.set_measure_overlay(&self.button, false);
        slot.set_clip_overlay(&self.button, true);
        slot
    }
}

pub(crate) struct Headings {
    pub(crate) widget: gtk::Box,
    columns: [SortHeading; 3],
}

impl Headings {
    pub(crate) fn bind_order(&self, action: &gio::SimpleAction) {
        for heading in &self.columns {
            heading.bind(action);
        }
    }

    pub(crate) fn align_with(&self, scroller: &gtk::ScrolledWindow) {
        let sync = {
            let (widget, scroller) = (self.widget.downgrade(), scroller.downgrade());
            move |adjustment: &gtk::Adjustment| {
                let (Some(widget), Some(scroller)) = (widget.upgrade(), scroller.upgrade()) else {
                    return;
                };
                let viewport = adjustment.page_size();
                if viewport > 0.0 {
                    let gutter = (f64::from(scroller.width()) - viewport).max(0.0).round() as i32;
                    if widget.margin_end() != gutter {
                        widget.set_margin_end(gutter);
                    }
                }
            }
        };
        scroller.hadjustment().connect_changed(sync.clone());
        scroller.connect_map(move |scroller| sync(&scroller.hadjustment()));
    }
}

pub(crate) fn local_headings() -> Headings {
    use DirectoryOrder::*;
    let name = SortHeading::new(
        "名称",
        "jwm-files-sort-name",
        NameAscending,
        NameDescending,
        NameAscending,
        gtk::Align::Start,
    );
    let kind_slot = gtk::Overlay::new();
    let kind_measure = column(KIND_CHARS, 0.0);
    kind_measure.set_can_target(false);
    kind_slot.set_child(Some(&kind_measure));
    let kind_heading = gtk::Label::new(Some("类型"));
    kind_heading.set_xalign(0.0);
    kind_heading.add_css_class("heading");
    kind_heading.add_css_class("dim-label");
    kind_heading.set_widget_name("jwm-files-heading-kind");
    kind_slot.add_overlay(&kind_heading);
    kind_slot.set_measure_overlay(&kind_heading, false);
    kind_slot.set_clip_overlay(&kind_heading, true);
    let size = SortHeading::new(
        "大小",
        "jwm-files-sort-size",
        SizeAscending,
        SizeDescending,
        SizeDescending,
        gtk::Align::End,
    );
    let time = SortHeading::new(
        "修改时间",
        "jwm-files-sort-modified",
        ModifiedAscending,
        ModifiedDescending,
        ModifiedDescending,
        gtk::Align::Start,
    );
    name.button.set_margin_start(8);
    let widget = local_columns(
        name.button.upcast_ref(),
        size.slot(SIZE_CHARS).upcast_ref(),
        time.slot(TIME_CHARS).upcast_ref(),
        kind_slot.upcast_ref(),
        None,
    );
    widget.add_css_class("jwm-list-headings");
    widget.set_margin_top(5);
    widget.set_margin_bottom(5);
    widget.set_visible(false);
    Headings {
        widget,
        columns: [name, size, time],
    }
}

pub(crate) fn headings() -> Headings {
    use DirectoryOrder::*;
    let name = SortHeading::new(
        "名称",
        "jwm-files-sort-name",
        NameAscending,
        NameDescending,
        NameAscending,
        gtk::Align::Start,
    );
    let size = SortHeading::new(
        "大小",
        "jwm-files-sort-size",
        SizeAscending,
        SizeDescending,
        SizeDescending,
        gtk::Align::End,
    );
    let time = SortHeading::new(
        "修改时间",
        "jwm-files-sort-modified",
        ModifiedAscending,
        ModifiedDescending,
        ModifiedDescending,
        gtk::Align::Start,
    );
    name.button.set_margin_start(8);
    let widget = columns(
        name.button.upcast_ref(),
        size.slot(SIZE_CHARS).upcast_ref(),
        time.slot(TIME_CHARS).upcast_ref(),
    );
    widget.add_css_class("jwm-list-headings");
    widget.set_margin_top(5);
    widget.set_margin_bottom(5);
    widget.set_visible(false);
    Headings {
        widget,
        columns: [name, size, time],
    }
}

pub(crate) fn active_view(stack: &gtk::Stack) -> Option<gtk::Widget> {
    let page = stack.visible_child()?;
    let scroller = if let Some(list_panel) = page.downcast_ref::<gtk::Box>() {
        list_panel
            .last_child()
            .and_downcast::<gtk::ScrolledWindow>()?
    } else {
        page.downcast::<gtk::ScrolledWindow>().ok()?
    };
    scroller.child()
}

/// The active primary view, only when it owns focus outside a popup.
pub(crate) fn focused_view(stack: &gtk::Stack) -> Option<gtk::Widget> {
    let view = active_view(stack)?;
    let focus = stack
        .root()
        .and_downcast::<gtk::Window>()
        .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window))?;
    if !(focus == *stack.upcast_ref::<gtk::Widget>() || focus == view || focus.is_ancestor(&view))
        || focus.ancestor(gtk::Popover::static_type()).is_some()
    {
        return None;
    }
    Some(view)
}

pub(crate) fn factory(
    model: &FileRowModel,
    reveal: &Rc<RevealWidget>,
    browser: &RowDragView,
    folder_targets: &Rc<FolderRowTargets>,
    details: bool,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup({
        let model = model.downgrade();
        let browser = browser.clone();
        let folder_targets = folder_targets.clone();
        move |_, object| {
            let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let name = gtk::Label::new(None);
            name.set_xalign(0.0);
            name.set_hexpand(true);
            name.set_margin_end(8);
            name.set_margin_top(5);
            name.set_margin_bottom(5);
            name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            // Resolve the exact filename when GTK requests a tooltip,
            // not each time the list factory rebinds a recycled row.
            name.set_has_tooltip(true);
            name.connect_query_tooltip({
                let model = model.clone();
                let item = item.downgrade();
                move |label, _, _, _, tooltip| {
                    let current = || -> Option<String> {
                        let item = item.upgrade()?;
                        let model = model.upgrade()?;
                        let child = item.child()?;
                        let bound = item.item()?;
                        if !label.is_mapped()
                            || !child.is_mapped()
                            || !label.is_ancestor(&child)
                            || model.item(item.position()).as_ref() != Some(&bound)
                        {
                            return None;
                        }
                        let row = bound.downcast_ref::<glib::BoxedAnyObject>()?;
                        let row = row.try_borrow::<RowPresentation>().ok()?;
                        Some(row.name.clone())
                    };
                    let Some(name) = current() else {
                        return false;
                    };
                    tooltip.set_text(Some(&name));
                    true
                }
            });
            let tags = gtk::Box::new(gtk::Orientation::Horizontal, 3);
            tags.add_css_class("jwm-tag-dots");
            tags.set_valign(gtk::Align::Center);
            tags.set_visible(false);
            let child = if details {
                local_detail_row(&name, &tags)
            } else {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                row.append(&name);
                tags.set_margin_end(8);
                row.append(&tags);
                row
            };
            child.add_css_class("jwm-file-row");
            let icon = gtk::Image::new();
            icon.set_pixel_size(20);
            icon.set_margin_start(10);
            icon.set_can_target(false);
            child.prepend(&icon);
            // Keyboard focus, context menus and drops all need the same live row.
            folder_targets.setup(item, &child);
            if let Some(model) = model.upgrade() {
                crate::row_context::install(child.upcast_ref(), item, &model, browser.clone());
            }
            item.set_child(Some(&child));
        }
    });
    factory.connect_unbind({
        let targets = folder_targets.clone();
        move |_, object| {
            if let Some(item) = object.downcast_ref::<gtk::ListItem>() {
                if let Some(child) = item.child() {
                    crate::row_model::unbind_cut_visual(&child);
                    unbind_row_tags(&child);
                }
                targets.unbind(item);
            }
        }
    });
    factory.connect_teardown({
        let targets = folder_targets.clone();
        move |_, object| {
            if let Some(item) = object.downcast_ref::<gtk::ListItem>() {
                if let Some(child) = item.child() {
                    crate::row_model::unbind_cut_visual(&child);
                    unbind_row_tags(&child);
                }
                targets.teardown(item);
            }
        }
    });
    let reveal = reveal.clone();
    factory.connect_bind(move |_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        if let (Some(row), Some(child)) = (
            item.item().and_downcast::<glib::BoxedAnyObject>(),
            item.child(),
        ) {
            let row = row.borrow::<RowPresentation>();
            bind_row(&child, &row);
        }
        if reveal.position.get() == Some(item.position()) {
            reveal.item.set(Some(item));
        }
    });
    factory
}

fn unbind_row_tags(child: &gtk::Widget) {
    if let Some(last) = child.last_child().and_downcast::<gtk::Box>()
        && last.has_css_class("jwm-tag-dots")
    {
        crate::file_tags::unbind_dots(&last);
    }
}

fn bind_row(child: &gtk::Widget, row: &RowPresentation) {
    let Some(icon) = child.first_child().and_downcast::<gtk::Image>() else {
        return;
    };
    let Some(name) = icon.next_sibling().and_downcast::<gtk::Label>() else {
        return;
    };
    if row.hidden {
        child.add_css_class("jwm-entry-hidden");
    } else {
        child.remove_css_class("jwm-entry-hidden");
    }
    if row.kind == FileKind::Symlink {
        child.add_css_class("jwm-entry-symlink");
    } else {
        child.remove_css_class("jwm-entry-symlink");
    }
    crate::row_model::bind_cut_visual(child, &row.path);
    row.icon.apply(&icon);
    name.set_text(row.list_label());
    bind_details(
        &name,
        row.bytes.filter(|_| row.kind == FileKind::Regular),
        row.modified,
    );
    if let Some(size) = name.next_sibling().and_downcast::<gtk::Label>()
        && let Some(time) = size.next_sibling().and_downcast::<gtk::Label>()
        && let Some(kind_col) = time.next_sibling().and_downcast::<gtk::Label>()
    {
        let kind = row.kind_label();
        kind_col.set_text(kind);
        kind_col.set_tooltip_text(Some(kind));
    }
    if let Some(tags) = child.last_child().and_downcast::<gtk::Box>()
        && tags.has_css_class("jwm-tag-dots")
    {
        crate::file_tags::bind_dots(&tags, &row.path);
    }
}

pub(super) fn bind_details(
    name: &gtk::Label,
    regular_bytes: Option<u64>,
    modified: Option<SystemTime>,
) {
    if let Some(size) = name.next_sibling().and_downcast::<gtk::Label>() {
        let display_size = regular_bytes
            .map(|bytes| glib::format_size_full(bytes, glib::FormatSizeFlags::IEC_UNITS));
        size.set_text(display_size.as_deref().unwrap_or("—"));
        let size_tip = regular_bytes.map(|bytes| format!("{bytes} 字节"));
        size.set_tooltip_text(size_tip.as_deref());
        if let Some(time) = size.next_sibling().and_downcast::<gtk::Label>() {
            let formatted = modified.and_then(local_datetime);
            let compact = formatted
                .as_ref()
                .and_then(|dt| dt.format("%Y-%m-%d %H:%M").ok());
            let full_modified = formatted
                .as_ref()
                .and_then(|dt| dt.format("%Y-%m-%d %H:%M:%S").ok());
            time.set_text(compact.as_deref().unwrap_or("—"));
            time.set_tooltip_text(full_modified.as_deref());
        }
    }
}

fn local_datetime(time: SystemTime) -> Option<glib::DateTime> {
    let seconds = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).ok()?,
        Err(error) => {
            let duration = error.duration();
            -i64::try_from(duration.as_secs()).ok()? - i64::from(duration.subsec_nanos() != 0)
        }
    };
    glib::DateTime::from_unix_local(seconds).ok()
}

pub(super) fn format_modified(time: SystemTime, format: &str) -> Option<glib::GString> {
    local_datetime(time)?.format(format).ok()
}
