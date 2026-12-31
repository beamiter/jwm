//! A page-scoped gallery with verified image thumbnails and shared row selection.

pub(in crate::knowledge_ui) mod video;

use super::{
    View,
    catalog::{FileCategory, SourceFile},
    display_path,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, ImagePreview, PreviewFormat, PreviewSize, decode_preview_image,
    open_indexed_preview, validate_indexed_regular,
};
use jwm_knowledge::{
    local_source,
    store::{SpaceId, Store},
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::Rc,
};

const THUMBNAIL_WORKERS: usize = 4;

pub(super) struct Pane {
    page: gtk::ScrolledWindow,
    grid: gtk::FlowBox,
    updating: Cell<bool>,
    epoch: Cell<u64>,
    cancel: RefCell<Option<Cancellation>>,
    videos: Rc<video::Controller>,
    large: Cell<bool>,
}

impl Pane {
    pub(super) fn new() -> Rc<Self> {
        let grid = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .activate_on_single_click(false)
            .min_children_per_line(1)
            .max_children_per_line(4)
            .row_spacing(8)
            .column_spacing(8)
            .homogeneous(true)
            .valign(gtk::Align::Start)
            .build();
        grid.set_widget_name("jwm-knowledge-source-gallery");
        let page = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&grid)
            .build();
        Rc::new(Self {
            videos: video::Controller::new(&page),
            large: Cell::default(),
            page,
            grid,
            updating: Cell::default(),
            epoch: Cell::default(),
            cancel: RefCell::default(),
        })
    }

    pub(super) fn widget(&self) -> &gtk::ScrolledWindow {
        &self.page
    }

    pub(super) fn set_large(&self, large: bool) {
        self.large.set(large);
        self.grid
            .set_max_children_per_line(if large { 2 } else { 4 });
        let mut row = self.grid.first_child();
        while let Some(child) = row {
            row = child.next_sibling();
            let Some(body) = child.first_child() else {
                continue;
            };
            let mut content = body.first_child();
            while let Some(widget) = content {
                content = widget.next_sibling();
                if let Ok(visual) = widget.downcast::<gtk::Stack>() {
                    visual.set_height_request(if large { 220 } else { 105 });
                }
            }
        }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        let weak = Rc::downgrade(view);
        self.grid.connect_selected_children_changed(move |grid| {
            let Some(view) = weak.upgrade().filter(|view| {
                !view.source_browser.updating.get()
                    && !view.source_browser.gallery.updating.get()
                    && !view.source_browser.filter_pending()
            }) else {
                return;
            };
            let list = &view.source_browser.list;
            if let Some(child) = grid.selected_children().first() {
                if let Some(row) = list.row_at_index(child.index()) {
                    list.select_row(Some(&row));
                }
            } else {
                list.unselect_all();
            }
        });
        let weak = Rc::downgrade(view);
        self.grid.connect_child_activated(move |grid, child| {
            let Some(view) = weak.upgrade() else { return };
            if view.source_browser.gallery.updating.get()
                || view.source_browser.filter_pending()
                || child.parent().as_ref() != Some(grid.upcast_ref())
            {
                return;
            }
            let list = &view.source_browser.list;
            if let Some(row) = list.row_at_index(child.index()) {
                list.select_row(Some(&row));
                list.emit_by_name::<()>("row-activated", &[&row]);
            }
        });
    }

    pub(super) fn select(&self, index: Option<i32>) {
        self.updating.set(true);
        if let Some(child) = index.and_then(|index| self.grid.child_at_index(index)) {
            self.grid.select_child(&child);
        } else {
            self.grid.unselect_all();
        }
        self.updating.set(false);
    }

    pub(super) fn cancel(&self) {
        self.videos.clear();
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }

    pub(super) fn clear(&self) {
        self.cancel();
        self.updating.set(true);
        while let Some(child) = self.grid.first_child() {
            self.grid.remove(&child);
        }
        self.updating.set(false);
    }

    pub(super) fn render(
        self: &Rc<Self>,
        space: SpaceId,
        files: Vec<SourceFile>,
        selected: Option<i32>,
        batch: &Rc<super::batch::Pane>,
    ) {
        self.clear();
        self.updating.set(true);
        let mut pending = VecDeque::new();
        for (index, file) in files.into_iter().enumerate() {
            let body = gtk::Box::new(gtk::Orientation::Vertical, 5);
            body.add_css_class("jwm-knowledge-gallery-card");
            body.set_margin_top(4);
            body.set_margin_bottom(4);
            body.set_margin_start(4);
            body.set_margin_end(4);
            batch.bind_check(&body, &file);
            let visual = gtk::Stack::builder()
                .height_request(if self.large.get() { 220 } else { 105 })
                .hexpand(true)
                .hhomogeneous(true)
                .vhomogeneous(true)
                .build();
            let icon = gtk::Image::from_icon_name(icon_name(file.category));
            icon.set_pixel_size(48);
            visual.add_named(&icon, Some("icon"));
            let picture = gtk::Picture::builder()
                .can_shrink(true)
                .hexpand(true)
                .build();
            picture.set_widget_name("jwm-knowledge-source-gallery-thumbnail");
            picture.set_alternative_text(Some(&display_path(&file.relative)));
            visual.add_named(&picture, Some("thumbnail"));
            body.append(&visual);
            let name = file
                .relative
                .file_name()
                .map(jwm_file_core::display_native_name)
                .unwrap_or_default();
            let title = gtk::Label::builder()
                .label(&name)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(20)
                .build();
            title.add_css_class("jwm-knowledge-row-title");
            body.append(&title);
            let detail = gtk::Label::builder()
                .label(format!(
                    "{} · {}",
                    file.category.label(),
                    super::file_size(file.bytes)
                ))
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(20)
                .build();
            detail.add_css_class("dim-label");
            body.append(&detail);
            body.set_tooltip_text(Some(&display_path(&file.full)));
            self.grid.insert(&body, -1);
            if file.category == FileCategory::Video {
                self.videos.add(space, file.clone(), &visual, &picture);
            }
            if file.category == FileCategory::Image {
                pending.push_back((index, file, visual.downgrade(), picture.downgrade()));
            }
        }
        self.updating.set(false);
        self.select(selected);
        self.videos.begin();
        let cancel = Cancellation::default();
        self.cancel.replace(Some(cancel.clone()));
        let epoch = self.epoch.get();
        let pending = Rc::new(RefCell::new(pending));
        for _ in 0..THUMBNAIL_WORKERS {
            let pending = pending.clone();
            let cancel = cancel.clone();
            let weak = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                loop {
                    if cancel.check().is_err() {
                        break;
                    }
                    let Some((_, file, visual, picture)) = pending.borrow_mut().pop_front() else {
                        break;
                    };
                    let Ok(hold) = crate::device_release::hold_transfer(&[&file.full]) else {
                        continue;
                    };
                    let work_cancel = cancel.clone();
                    let result =
                        gio::spawn_blocking(move || thumbnail(space, &file, &work_cancel)).await;
                    drop(hold);
                    let Some(pane) = weak.upgrade().filter(|pane| pane.epoch.get() == epoch) else {
                        break;
                    };
                    let (Some(visual), Some(picture), Ok(Ok(image))) =
                        (visual.upgrade(), picture.upgrade(), result)
                    else {
                        continue;
                    };
                    let texture = gdk::MemoryTexture::new(
                        image.width as i32,
                        image.height as i32,
                        gdk::MemoryFormat::R8g8b8a8,
                        &glib::Bytes::from_owned(image.rgba),
                        image.width as usize * 4,
                    );
                    picture.set_paintable(Some(&texture));
                    visual.set_visible_child_name("thumbnail");
                    drop(pane);
                }
            });
        }
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(in crate::knowledge_ui) fn icon_name(category: FileCategory) -> &'static str {
    match category {
        FileCategory::Image => "image-x-generic-symbolic",
        FileCategory::Audio => "audio-x-generic-symbolic",
        FileCategory::Video => "video-x-generic-symbolic",
        FileCategory::Pdf => "application-pdf-symbolic",
        FileCategory::Html => "text-html-symbolic",
        FileCategory::Table => "x-office-spreadsheet-symbolic",
        FileCategory::Canvas | FileCategory::Code => "text-x-script-symbolic",
        _ => "text-x-generic-symbolic",
    }
}

pub(in crate::knowledge_ui) fn thumbnail(
    space: SpaceId,
    file: &SourceFile,
    cancel: &Cancellation,
) -> Result<ImagePreview, String> {
    let authorized = || -> Result<(), String> {
        cancel.check().map_err(|error| error.to_string())?;
        let root = Store::from_environment()
            .and_then(|store| store.roots(space))
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|root| root.path == file.root)
            .ok_or("Source authorization changed")?;
        let identity =
            local_source::root_identity(&file.root).map_err(|error| error.to_string())?;
        if root.identity != identity.key_bytes()
            || identity.device != file.root_identity.device
            || identity.inode != file.root_identity.inode
        {
            return Err("Source root changed".into());
        }
        Ok(())
    };
    authorized()?;
    let source = open_indexed_preview(
        &file.root,
        file.root_identity,
        &file.relative,
        file.parent_identity,
        file.identity,
        cancel,
    )
    .map_err(|error| error.to_string())?;
    let format = if file
        .relative
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("png"))
    {
        PreviewFormat::Png
    } else {
        PreviewFormat::Jpeg
    };
    let cache = source.image_disk_cache();
    let size = PreviewSize::Fit {
        width: 256,
        height: 160,
    };
    let image = if let Some(image) = cache
        .as_ref()
        .and_then(|cache| cache.load(format, size, cancel).ok().flatten())
    {
        source.verify(cancel).map_err(|error| error.to_string())?;
        image.image
    } else {
        let bytes = source
            .read_image_bytes(cancel)
            .map_err(|error| error.to_string())?;
        match cache {
            Some(cache) => cache.decode(&bytes, format, size, cancel),
            None => decode_preview_image(&bytes, format, size, cancel),
        }
        .map_err(|error| error.to_string())?
        .image
    };
    validate_indexed_regular(
        &file.root,
        file.root_identity,
        &file.relative,
        file.parent_identity,
        file.identity,
        cancel,
    )
    .map_err(|error| error.to_string())?;
    authorized()?;
    Ok(image)
}
