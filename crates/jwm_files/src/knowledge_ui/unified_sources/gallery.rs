//! Visible-page thumbnails using the same grants and identities as the reader.

use super::{Pane, batch::Batch, model};
use crate::{
    device_release,
    knowledge_ui::{
        remote_sources::{self, marks},
        source_browser::{catalog::FileCategory, gallery as local},
    },
    remote_location::{RemoteEntryKind, RemoteLocation},
    remote_ssh,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, ImagePreview, PreviewFormat, PreviewSize, decode_preview_image};
use jwm_knowledge::store::SpaceId;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

mod video;

const WORKERS: usize = 3;
const REMOTE_BYTES: usize = 8 * 1024 * 1024;
const THUMBNAIL_SIZE: PreviewSize = PreviewSize::Fit {
    width: 320,
    height: 200,
};

struct Pending {
    card: gtk::glib::WeakRef<gtk::Widget>,
    visual: gtk::glib::WeakRef<gtk::Stack>,
    picture: gtk::glib::WeakRef<gtk::Picture>,
    target: model::Target,
}

pub(super) struct Gallery {
    videos: Rc<video::Controller>,
    local_videos: Rc<local::video::Controller>,
    page: gtk::ScrolledWindow,
    cards: gtk::FlowBox,
    active: Cell<usize>,
    pending: RefCell<Vec<Pending>>,
    space: Cell<Option<SpaceId>>,
    selecting: Cell<bool>,
    operation: RefCell<(gio::Cancellable, Cancellation)>,
    epoch: Cell<u64>,
}

impl Gallery {
    pub(super) fn new() -> Rc<Self> {
        let cards = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .activate_on_single_click(false)
            .min_children_per_line(1)
            .max_children_per_line(4)
            .row_spacing(8)
            .column_spacing(8)
            .homogeneous(true)
            .valign(gtk::Align::Start)
            .build();
        cards.set_widget_name("jwm-knowledge-unified-gallery");
        let page = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .min_content_width(190)
            .vexpand(true)
            .child(&cards)
            .build();
        Rc::new(Self {
            videos: video::Controller::new(&page),
            local_videos: local::video::Controller::new(&page),
            page,
            cards,
            active: Cell::default(),
            pending: RefCell::default(),
            space: Cell::default(),
            selecting: Cell::default(),
            operation: RefCell::new((gio::Cancellable::new(), Cancellation::default())),
            epoch: Cell::default(),
        })
    }

    pub(super) fn widget(&self) -> &gtk::ScrolledWindow {
        &self.page
    }

    pub(super) fn connect(self: &Rc<Self>, pane: &Rc<Pane>) {
        let weak = Rc::downgrade(self);
        let owner = Rc::downgrade(pane);
        self.cards.connect_selected_children_changed(move |cards| {
            if let (Some(gallery), Some(pane)) = (weak.upgrade(), owner.upgrade())
                && !gallery.selecting.get()
                && !pane.rebuilding.get()
            {
                if let Some(child) = cards.selected_children().first() {
                    if let Some(row) = pane.rows.row_at_index(child.index()) {
                        pane.rows.select_row(Some(&row));
                    }
                } else {
                    pane.rows.unselect_all();
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.page.connect_map(move |_| {
            if let Some(gallery) = weak.upgrade() {
                gallery.schedule();
            }
        });
        let weak = Rc::downgrade(self);
        self.page.vadjustment().connect_value_changed(move |_| {
            if let Some(gallery) = weak.upgrade() {
                gallery.fill_visible();
            }
        });
        let weak = Rc::downgrade(self);
        self.page.vadjustment().connect_page_size_notify(move |_| {
            if let Some(gallery) = weak.upgrade() {
                gallery.schedule();
            }
        });
    }

    pub(super) fn select(&self, row: Option<usize>) {
        self.selecting.set(true);
        if let Some(child) = row.and_then(|index| self.cards.child_at_index(index as i32)) {
            self.cards.select_child(&child);
        } else {
            self.cards.unselect_all();
        }
        self.selecting.set(false);
    }

    pub(super) fn clear(&self) {
        self.cancel();
        self.pending.borrow_mut().clear();
        self.space.set(None);
        self.selecting.set(true);
        while let Some(child) = self.cards.first_child() {
            self.cards.remove(&child);
        }
        self.selecting.set(false);
    }

    fn cancel(&self) {
        self.videos.clear();
        self.local_videos.clear();
        let (remote, local) = self
            .operation
            .replace((gio::Cancellable::new(), Cancellation::default()));
        remote.cancel();
        local.cancel();
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.active.set(0);
    }

    pub(super) fn render(
        self: &Rc<Self>,
        space: SpaceId,
        hits: &[model::Hit],
        batch: &Rc<Batch>,
        selected: Option<usize>,
    ) {
        self.clear();
        self.space.set(Some(space));
        self.selecting.set(true);
        let mut pending = self.pending.borrow_mut();
        for hit in hits {
            let content = gtk::Box::new(gtk::Orientation::Vertical, 5);
            content.add_css_class("jwm-knowledge-gallery-card");
            content.set_tooltip_text(Some(&format!("{}\n{}", hit.source.label(), hit.relative)));
            content.append(&batch.check(hit.target.clone(), &hit.name));
            let visual = gtk::Stack::builder()
                .height_request(112)
                .hexpand(true)
                .hhomogeneous(true)
                .vhomogeneous(true)
                .build();
            let icon = gtk::Image::from_icon_name(local::icon_name(hit.kind));
            icon.set_pixel_size(42);
            visual.add_named(&icon, Some("icon"));
            let picture = gtk::Picture::builder()
                .can_shrink(true)
                .hexpand(true)
                .alternative_text(&hit.name)
                .build();
            picture.set_widget_name("jwm-knowledge-unified-thumbnail");
            visual.add_named(&picture, Some("thumbnail"));
            content.append(&visual);
            let title = card_text(&hit.name);
            title.set_widget_name("jwm-knowledge-unified-gallery-name");
            title.add_css_class("jwm-knowledge-row-title");
            content.append(&title);
            let detail = card_text(&format!("{} · {}", hit.kind.label(), hit.source.label()));
            detail.add_css_class("dim-label");
            content.append(&detail);
            self.cards.insert(&content, -1);
            if hit.kind == FileCategory::Video && !hit.stale {
                match &hit.target {
                    model::Target::Local { file, .. } => {
                        self.local_videos
                            .add(space, file.as_ref().clone(), &visual, &picture)
                    }
                    model::Target::Sftp { root, target } => {
                        self.videos
                            .add(space, root.clone(), target.clone(), &visual, &picture)
                    }
                }
            }
            if hit.kind == FileCategory::Image && !hit.stale {
                pending.push(Pending {
                    card: content.upcast_ref::<gtk::Widget>().downgrade(),
                    visual: visual.downgrade(),
                    picture: picture.downgrade(),
                    target: hit.target.clone(),
                });
            }
        }
        drop(pending);
        self.selecting.set(false);
        self.select(selected);
        self.videos.begin();
        self.local_videos.begin();
        self.schedule();
    }

    fn schedule(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.page.add_tick_callback(move |_, _| {
            if let Some(gallery) = weak.upgrade() {
                gallery.fill_visible();
            }
            glib::ControlFlow::Break
        });
    }

    fn fill_visible(self: &Rc<Self>) {
        let Some(space) = self.space.get().filter(|_| self.page.is_mapped()) else {
            return;
        };
        let height = self.page.height() as f32;
        if height <= 0.0 {
            return;
        }
        while self.active.get() < WORKERS {
            let mut pending = self.pending.borrow_mut();
            let Some(index) = pending.iter().position(|job| {
                job.card
                    .upgrade()
                    .and_then(|card| card.compute_bounds(&self.page))
                    .is_some_and(|bounds| bounds.y() < height && bounds.y() + bounds.height() > 0.0)
            }) else {
                return;
            };
            let job = pending.remove(index);
            drop(pending);
            self.active.set(self.active.get() + 1);
            let (remote, local) = self.operation.borrow().clone();
            let epoch = self.epoch.get();
            let weak = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                let result = image(space, job.target, &remote, &local).await;
                let Some(gallery) = weak
                    .upgrade()
                    .filter(|gallery| gallery.epoch.get() == epoch)
                else {
                    return;
                };
                gallery.active.set(gallery.active.get() - 1);
                if let (Ok(image), Some(picture), Some(visual)) =
                    (result, job.picture.upgrade(), job.visual.upgrade())
                {
                    let pixels = gdk::MemoryTexture::new(
                        image.width as i32,
                        image.height as i32,
                        gdk::MemoryFormat::R8g8b8a8,
                        &glib::Bytes::from_owned(image.rgba),
                        image.width as usize * 4,
                    );
                    picture.set_paintable(Some(&pixels));
                    visual.set_visible_child_name("thumbnail");
                }
                gallery.fill_visible();
            });
        }
    }
}

impl Drop for Gallery {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn image(
    space: SpaceId,
    target: model::Target,
    remote_cancel: &gio::Cancellable,
    local_cancel: &Cancellation,
) -> Result<ImagePreview, String> {
    match target {
        model::Target::Local { file, .. } => {
            let _held = device_release::hold_transfer(&[&file.full]).map_err(str::to_owned)?;
            let cancel = local_cancel.clone();
            gio::spawn_blocking(move || local::thumbnail(space, &file, &cancel))
                .await
                .map_err(|_| "无法生成本地缩略图。".to_owned())?
        }
        model::Target::Sftp { root, target } => {
            let result = glib::future_with_timeout(
                Duration::from_secs(12),
                remote_image(space, root, target, remote_cancel, local_cancel),
            )
            .await;
            result.map_err(|_| "远程缩略图读取超时。".to_owned())?
        }
    }
}

async fn remote_image(
    space: SpaceId,
    root: RemoteLocation,
    target: RemoteLocation,
    remote_cancel: &gio::Cancellable,
    local_cancel: &Cancellation,
) -> Result<ImagePreview, String> {
    let RemoteLocation::Sftp { path, .. } = &target else {
        return Err("无效的远程图像来源。".into());
    };
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    let format = if extension.eq_ignore_ascii_case("png") {
        PreviewFormat::Png
    } else if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
        PreviewFormat::Jpeg
    } else {
        return Err("此图像格式没有缩略图。".into());
    };
    let witness = marks::Target {
        root: root.clone(),
        location: target.clone(),
        kind: RemoteEntryKind::File,
    };
    remote_sources::verify_saved_root(space, &root).await?;
    marks::verify(&witness, remote_cancel).await?;
    let bytes = remote_ssh::read_document(&target.uri(), REMOTE_BYTES, remote_cancel).await?;
    marks::verify(&witness, remote_cancel).await?;
    remote_sources::verify_saved_root(space, &root).await?;
    let cancel = local_cancel.clone();
    gio::spawn_blocking(move || {
        decode_preview_image(&bytes, format, THUMBNAIL_SIZE, &cancel)
            .map(|image| image.image)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|_| "无法解码远程缩略图。".to_owned())?
}

fn card_text(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .max_width_chars(22)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build()
}
