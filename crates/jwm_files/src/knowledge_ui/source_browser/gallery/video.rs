//! Viewport-scoped video posters and one muted hover preview.

use super::super::catalog::SourceFile;
use crate::{device_release, knowledge_ui::media_stream};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_content_core::FileVersion;
use jwm_file_core::{Cancellation, PreviewSource, open_indexed_preview, validate_indexed_regular};
use jwm_knowledge::{
    local_source,
    store::{SpaceId, Store},
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fs::File,
    os::fd::AsRawFd,
    rc::Rc,
    time::{Duration, Instant},
};

const POSTER_DECODERS: usize = 2;
const CACHE_ENTRIES: usize = 180;
const HOVER_DELAY: Duration = Duration::from_millis(220);
const POSTER_TIMEOUT: Duration = Duration::from_secs(4);

struct Input {
    source: PreviewSource,
    file: SourceFile,
    space: SpaceId,
}

impl Input {
    fn verify(&self) -> Result<(), String> {
        authorize(self.space, &self.file)?;
        let cancel = Cancellation::default();
        self.source
            .verify(&cancel)
            .map_err(|error| error.to_string())?;
        validate_indexed_regular(
            &self.file.root,
            self.file.root_identity,
            &self.file.relative,
            self.file.parent_identity,
            self.file.identity,
            &cancel,
        )
        .map_err(|error| error.to_string())
    }
}

fn authorize(space: SpaceId, file: &SourceFile) -> Result<(), String> {
    let roots = Store::from_environment()
        .and_then(|store| store.roots(space))
        .map_err(|error| error.to_string())?;
    let root = roots
        .iter()
        .find(|root| root.path == file.root)
        .ok_or("来源目录已移除。")?;
    let identity = local_source::root_identity(&file.root).map_err(|error| error.to_string())?;
    if root.identity != identity.key_bytes()
        || (identity.device, identity.inode)
            != (file.root_identity.device, file.root_identity.inode)
    {
        return Err("来源目录已改变。".into());
    }
    Ok(())
}

fn open(space: SpaceId, file: SourceFile, cancel: &Cancellation) -> Result<Input, String> {
    authorize(space, &file)?;
    let source = open_indexed_preview(
        &file.root,
        file.root_identity,
        &file.relative,
        file.parent_identity,
        file.identity,
        cancel,
    )
    .map_err(|error| error.to_string())?;
    let input = Input {
        source,
        file,
        space,
    };
    input.verify()?;
    Ok(input)
}

struct Playing {
    stream: media_stream::Stream,
    input: Option<Input>,
    _descriptor: File,
    _hold: Option<device_release::TransferGuard>,
    hover: bool,
    started: Instant,
    sought: bool,
    checked: Instant,
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.stream.pause();
        self.stream.clear();
    }
}

struct Card {
    file: SourceFile,
    space: SpaceId,
    visual: glib::WeakRef<gtk::Stack>,
    picture: glib::WeakRef<gtk::Picture>,
    surface: gtk::Picture,
    entered: Cell<Option<Instant>>,
    poster: RefCell<Option<gdk::Texture>>,
    loading: Cell<bool>,
    verifying: Cell<bool>,
    failed: Cell<bool>,
    epoch: Cell<u64>,
    cancel: RefCell<Option<Cancellation>>,
    playing: RefCell<Option<Playing>>,
}

impl Card {
    fn verify_hover(self: &Rc<Self>, input: &Input) {
        let version = input.source.version();
        let descriptor = input.source.clone_input();
        let file = input.file.clone();
        let space = input.space;
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let verified = gio::spawn_blocking(move || {
                let descriptor = descriptor.map_err(|error| error.to_string())?;
                authorize(space, &file)?;
                if FileVersion::from(&descriptor.metadata().map_err(|error| error.to_string())?)
                    != version
                {
                    return Err("来源文件已改变。".to_owned());
                }
                validate_indexed_regular(
                    &file.root,
                    file.root_identity,
                    &file.relative,
                    file.parent_identity,
                    file.identity,
                    &Cancellation::default(),
                )
                .map_err(|error| error.to_string())
            })
            .await
            .is_ok_and(|result| result.is_ok());
            if let Some(card) = weak.upgrade() {
                card.verifying.set(false);
                if card.epoch.get() == epoch && !verified {
                    card.failed.set(true);
                    card.poster.take();
                    if let Some(picture) = card.picture.upgrade() {
                        picture.set_paintable(None::<&gdk::Paintable>);
                    }
                    card.stop();
                }
            }
        });
    }

    fn stop(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.playing.take();
        self.loading.set(false);
        self.surface.set_paintable(None::<&gdk::Paintable>);
        if let Some(visual) = self.visual.upgrade() {
            if self.poster.borrow().is_some() {
                visual.set_visible_child_name("thumbnail");
            } else {
                visual.set_visible_child_name("icon");
            }
        }
    }

    fn visible(&self, viewport: &gtk::ScrolledWindow) -> bool {
        let Some(visual) = self.visual.upgrade().filter(|visual| visual.is_mapped()) else {
            return false;
        };
        let Some(bounds) = visual.compute_bounds(viewport) else {
            return false;
        };
        bounds.y() + bounds.height() >= -80.0 && bounds.y() <= viewport.height() as f32 + 80.0
    }

    fn start(self: &Rc<Self>, controller: &Rc<Controller>, hover: bool) {
        if self.loading.get() || self.failed.get() || self.playing.borrow().is_some() {
            return;
        }
        let Ok(hold) = device_release::hold_transfer(&[&self.file.full]) else {
            return;
        };
        let file = self.file.clone();
        let space = self.space;
        let cancel = Cancellation::default();
        self.cancel.replace(Some(cancel.clone()));
        self.loading.set(true);
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        let owner = Rc::downgrade(controller);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || open(space, file, &cancel)).await;
            let (Some(card), Some(owner)) = (
                weak.upgrade().filter(|card| card.epoch.get() == epoch),
                owner.upgrade(),
            ) else {
                return;
            };
            card.cancel.take();
            card.loading.set(false);
            let Ok(Ok(input)) = result else {
                card.failed.set(true);
                return;
            };
            if !card.visible(&owner.viewport) || hover && card.entered.get().is_none() {
                return;
            }
            let key = input.source.version();
            if !hover && let Some(texture) = owner.cached(key) {
                card.publish(texture);
                return;
            }
            let descriptor = match input.source.clone_input() {
                Ok(descriptor) => descriptor,
                Err(_) => {
                    card.failed.set(true);
                    return;
                }
            };
            // The descriptor retained by Input has the same pinned source inode.
            let uri =
                gio::File::for_path(format!("/proc/self/fd/{}", descriptor.as_raw_fd())).uri();
            let stream = match media_stream::Stream::for_thumbnail_uri(&uri) {
                Ok(stream) => stream,
                Err(_) => {
                    card.failed.set(true);
                    return;
                }
            };
            stream.set_muted(true);
            stream.set_loop(hover);
            if hover {
                card.surface.set_paintable(Some(&stream));
                if let Some(visual) = card.visual.upgrade() {
                    visual.set_visible_child_name("hover");
                }
                stream.play();
            }
            card.playing.replace(Some(Playing {
                stream,
                input: Some(input),
                _descriptor: descriptor,
                _hold: Some(hold),
                hover,
                started: Instant::now(),
                sought: false,
                checked: Instant::now(),
            }));
        });
    }

    fn publish(&self, texture: gdk::Texture) {
        self.poster.replace(Some(texture.clone()));
        if let Some(picture) = self.picture.upgrade() {
            picture.set_paintable(Some(&texture));
        }
        if let Some(visual) = self.visual.upgrade() {
            visual.set_visible_child_name("thumbnail");
        }
    }
}

pub(in crate::knowledge_ui) struct Controller {
    viewport: gtk::ScrolledWindow,
    cards: RefCell<Vec<Rc<Card>>>,
    timer: RefCell<Option<glib::SourceId>>,
    cache: RefCell<VecDeque<(FileVersion, gdk::Texture)>>,
}

impl Controller {
    pub(in crate::knowledge_ui) fn new(viewport: &gtk::ScrolledWindow) -> Rc<Self> {
        let value = Rc::new(Self {
            viewport: viewport.clone(),
            cards: RefCell::default(),
            timer: RefCell::default(),
            cache: RefCell::default(),
        });
        let weak = Rc::downgrade(&value);
        viewport.connect_unmap(move |_| {
            if let Some(value) = weak.upgrade() {
                value.stop_all();
            }
        });
        value
    }

    pub(in crate::knowledge_ui) fn add(
        self: &Rc<Self>,
        space: SpaceId,
        file: SourceFile,
        visual: &gtk::Stack,
        picture: &gtk::Picture,
    ) {
        let surface = gtk::Picture::builder()
            .can_shrink(true)
            .hexpand(true)
            .build();
        surface.set_widget_name("jwm-knowledge-gallery-video-hover");
        surface.set_alternative_text(Some("静音悬停预览"));
        visual.add_named(&surface, Some("hover"));
        picture.set_widget_name("jwm-knowledge-gallery-video-poster");
        let card = Rc::new(Card {
            file,
            space,
            visual: visual.downgrade(),
            picture: picture.downgrade(),
            surface,
            entered: Cell::new(None),
            poster: RefCell::default(),
            loading: Cell::default(),
            verifying: Cell::default(),
            failed: Cell::default(),
            epoch: Cell::default(),
            cancel: RefCell::default(),
            playing: RefCell::default(),
        });
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(&card);
        motion.connect_enter(move |_, _, _| {
            if let Some(card) = weak.upgrade() {
                let animate = gtk::Settings::default()
                    .is_some_and(|settings| settings.is_gtk_enable_animations());
                if animate {
                    card.failed.set(false);
                    card.entered.set(Some(Instant::now()));
                }
            }
        });
        let weak = Rc::downgrade(&card);
        motion.connect_leave(move |_| {
            if let Some(card) = weak.upgrade() {
                card.entered.set(None);
                if card
                    .playing
                    .borrow()
                    .as_ref()
                    .is_some_and(|playing| playing.hover)
                    || card.loading.get()
                {
                    card.stop();
                }
            }
        });
        visual.add_controller(motion);
        self.cards.borrow_mut().push(card);
    }

    pub(in crate::knowledge_ui) fn begin(self: &Rc<Self>) {
        if self.timer.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.timer.replace(Some(glib::timeout_add_local(
            Duration::from_millis(60),
            move || {
                let Some(controller) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                controller.tick();
                glib::ControlFlow::Continue
            },
        )));
    }

    pub(in crate::knowledge_ui) fn clear(&self) {
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
        self.stop_all();
        self.cards.borrow_mut().clear();
    }

    fn stop_all(&self) {
        for card in self.cards.borrow().iter() {
            card.entered.set(None);
            card.stop();
        }
    }

    fn cached(&self, key: FileVersion) -> Option<gdk::Texture> {
        let mut cache = self.cache.borrow_mut();
        let at = cache.iter().position(|(version, _)| *version == key)?;
        let item = cache.remove(at)?;
        let texture = item.1.clone();
        cache.push_back(item);
        Some(texture)
    }

    fn tick(self: &Rc<Self>) {
        if !self.viewport.is_mapped() {
            return;
        }
        let cards = self.cards.borrow();
        let hovered = cards.iter().find(|card| {
            card.visible(&self.viewport)
                && card
                    .entered
                    .get()
                    .is_some_and(|start| start.elapsed() >= HOVER_DELAY)
        });
        for card in cards.iter() {
            let active_hover = card
                .playing
                .borrow()
                .as_ref()
                .is_some_and(|playing| playing.hover);
            if !card.visible(&self.viewport)
                || active_hover && hovered.is_none_or(|hovered| !Rc::ptr_eq(card, hovered))
            {
                card.stop();
            }
        }
        if let Some(card) = hovered {
            if card
                .playing
                .borrow()
                .as_ref()
                .is_some_and(|playing| !playing.hover)
            {
                card.stop();
            }
            card.start(self, true);
        }
        for card in cards.iter() {
            let mut finish = None;
            {
                let mut playing = card.playing.borrow_mut();
                if let Some(active) = playing.as_mut() {
                    if active.stream.error().is_some() {
                        card.failed.set(true);
                        finish = Some(None);
                    } else if !active.hover {
                        if active.stream.is_prepared()
                            && active.stream.is_seekable()
                            && !active.sought
                        {
                            active.sought = true;
                            active
                                .stream
                                .seek(350_000.min(active.stream.duration() / 10));
                        } else if active.sought
                            && !active.stream.is_seeking()
                            && active.stream.intrinsic_width() > 0
                        {
                            let texture = poster(&self.viewport, &active.stream);
                            if let Some(texture) = texture {
                                finish = Some(Some((
                                    active
                                        .input
                                        .as_ref()
                                        .expect("active input")
                                        .source
                                        .version(),
                                    texture,
                                )));
                            }
                        }
                        if active.started.elapsed() > POSTER_TIMEOUT {
                            finish = Some(None);
                        }
                    } else if active.checked.elapsed() > Duration::from_secs(1)
                        && !card.verifying.replace(true)
                    {
                        active.checked = Instant::now();
                        if let Some(input) = active.input.as_ref() {
                            card.verify_hover(input);
                        }
                    }
                }
            }
            if let Some(result) = finish {
                if let Some(mut active) = card.playing.take() {
                    let input = active.input.take().expect("active input");
                    let hold = active._hold.take();
                    drop(active);
                    let Some((key, texture)) = result else {
                        card.failed.set(true);
                        card.poster.take();
                        if let Some(picture) = card.picture.upgrade() {
                            picture.set_paintable(None::<&gdk::Paintable>);
                        }
                        card.stop();
                        continue;
                    };
                    let weak = Rc::downgrade(card);
                    let owner = Rc::downgrade(self);
                    let epoch = card.epoch.get();
                    card.loading.set(true);
                    glib::spawn_future_local(async move {
                        let _hold = hold;
                        let verified = gio::spawn_blocking(move || input.verify())
                            .await
                            .is_ok_and(|result| result.is_ok());
                        if let (Some(card), Some(owner)) = (
                            weak.upgrade().filter(|card| card.epoch.get() == epoch),
                            owner.upgrade(),
                        ) {
                            card.loading.set(false);
                            if !verified {
                                card.failed.set(true);
                                return;
                            }
                            card.publish(texture.clone());
                            let mut cache = owner.cache.borrow_mut();
                            cache.push_back((key, texture));
                            while cache.len() > CACHE_ENTRIES {
                                cache.pop_front();
                            }
                        }
                    });
                }
            }
        }
        let mut active = cards
            .iter()
            .filter(|card| {
                card.loading.get()
                    || card
                        .playing
                        .borrow()
                        .as_ref()
                        .is_some_and(|playing| !playing.hover)
            })
            .count();
        for card in cards.iter() {
            if active >= POSTER_DECODERS {
                break;
            }
            if card.poster.borrow().is_none()
                && !card.failed.get()
                && card.visible(&self.viewport)
                && card.entered.get().is_none()
                && !card.loading.get()
                && card.playing.borrow().is_none()
            {
                card.start(self, false);
                active += 1;
            }
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.clear();
    }
}

pub(in crate::knowledge_ui) fn poster(
    viewport: &gtk::ScrolledWindow,
    stream: &media_stream::Stream,
) -> Option<gdk::Texture> {
    let renderer = viewport.native()?.renderer()?;
    let image = stream.current_image();
    let (width, height) = (
        f64::from(image.intrinsic_width()),
        f64::from(image.intrinsic_height()),
    );
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let ratio = (256.0 / width).min(160.0 / height).min(1.0);
    let (width, height) = (
        (width * ratio).round().max(1.0),
        (height * ratio).round().max(1.0),
    );
    let snapshot = gtk::Snapshot::new();
    image.snapshot(&snapshot, width, height);
    let bounds = gtk::graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
    Some(renderer.render_texture(&snapshot.to_node()?, Some(&bounds)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ui::source_browser::catalog::scan_roots;
    use std::{fs, path::PathBuf};

    fn until(condition: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            if condition() {
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        panic!("gallery video state did not advance");
    }

    #[test]
    #[ignore = "requires isolated GTK/XDG and FFmpeg with H264 encoder"]
    fn native_gallery_video_posters_hover_and_cleanup_follow_viewport() {
        gtk::init().unwrap();
        gtk::Settings::default()
            .unwrap()
            .set_property("gtk-enable-animations", true);
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated data"));
        assert!(data.starts_with(std::env::temp_dir()));
        let folder = data.join("gallery-video-fixture");
        fs::create_dir_all(&folder).unwrap();
        let clip = folder.join("motion.mp4");
        let result = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x96:r=25",
                "-t",
                "5",
                "-an",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&clip)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Video gallery").unwrap();
        let identity = local_source::root_identity(&folder).unwrap();
        store
            .allow_root(space, &folder, &identity.key_bytes())
            .unwrap();
        let file = scan_roots(&store.roots(space).unwrap(), &[], &Cancellation::default())
            .unwrap()
            .files
            .remove(0);
        let viewport = gtk::ScrolledWindow::builder().vexpand(true).build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let controller = Controller::new(&viewport);
        let visual = gtk::Stack::builder().height_request(150).build();
        visual.add_named(
            &gtk::Image::from_icon_name("video-x-generic-symbolic"),
            Some("icon"),
        );
        let picture = gtk::Picture::new();
        visual.add_named(&picture, Some("thumbnail"));
        body.append(&visual);
        let spacer = gtk::Box::builder().height_request(1800).build();
        body.append(&spacer);
        let distant = gtk::Stack::builder().height_request(150).build();
        distant.add_named(
            &gtk::Image::from_icon_name("video-x-generic-symbolic"),
            Some("icon"),
        );
        let distant_picture = gtk::Picture::new();
        distant.add_named(&distant_picture, Some("thumbnail"));
        body.append(&distant);
        viewport.set_child(Some(&body));
        controller.add(space, file.clone(), &visual, &picture);
        controller.add(space, file, &distant, &distant_picture);
        let window = gtk::Window::builder()
            .default_width(360)
            .default_height(320)
            .child(&viewport)
            .build();
        window.present();
        controller.begin();
        until(|| picture.paintable().is_some());
        assert!(
            distant_picture.paintable().is_none(),
            "offscreen video was not decoded"
        );
        assert_eq!(controller.cache.borrow().len(), 1);
        let motion = visual
            .observe_controllers()
            .into_iter()
            .filter_map(Result::ok)
            .find_map(|item| item.downcast::<gtk::EventControllerMotion>().ok())
            .unwrap();
        motion.emit_by_name::<()>("enter", &[&10.0f64, &10.0f64]);
        until(|| {
            controller.cards.borrow()[0]
                .playing
                .borrow()
                .as_ref()
                .is_some_and(|active| active.hover && active.stream.timestamp() > 150_000)
        });
        let stream = controller.cards.borrow()[0]
            .playing
            .borrow()
            .as_ref()
            .unwrap()
            .stream
            .clone();
        assert!(stream.is_playing() && stream.is_muted());
        assert!(stream.intrinsic_width() > 0);
        motion.emit_by_name::<()>("leave", &[]);
        until(|| controller.cards.borrow()[0].playing.borrow().is_none());
        assert!(
            !stream.is_prepared(),
            "hover decoder released on pointer exit"
        );
        assert_eq!(visual.visible_child_name().as_deref(), Some("thumbnail"));
        gtk::Settings::default()
            .unwrap()
            .set_property("gtk-enable-animations", false);
        motion.emit_by_name::<()>("enter", &[&10.0f64, &10.0f64]);
        assert!(controller.cards.borrow()[0].entered.get().is_none());
        gtk::Settings::default()
            .unwrap()
            .set_property("gtk-enable-animations", true);
        motion.emit_by_name::<()>("enter", &[&10.0f64, &10.0f64]);
        until(|| {
            controller.cards.borrow()[0]
                .playing
                .borrow()
                .as_ref()
                .is_some_and(|active| active.hover)
        });
        let stream = controller.cards.borrow()[0]
            .playing
            .borrow()
            .as_ref()
            .unwrap()
            .stream
            .clone();
        window.set_visible(false);
        until(|| !stream.is_prepared() && controller.cards.borrow()[0].playing.borrow().is_none());
        window.set_visible(true);
        until(|| visual.is_mapped());
        motion.emit_by_name::<()>("enter", &[&10.0f64, &10.0f64]);
        until(|| {
            controller.cards.borrow()[0]
                .playing
                .borrow()
                .as_ref()
                .is_some_and(|active| {
                    active.hover
                        && active.stream.is_prepared()
                        && active.stream.timestamp() > 150_000
                })
        });
        let stream = controller.cards.borrow()[0]
            .playing
            .borrow()
            .as_ref()
            .unwrap()
            .stream
            .clone();
        fs::rename(&clip, folder.join("previous.mp4")).unwrap();
        fs::write(&clip, "different source at the same path").unwrap();
        until(|| !stream.is_prepared() && controller.cards.borrow()[0].playing.borrow().is_none());
        assert!(
            picture.paintable().is_none(),
            "replaced sources hide their old poster"
        );
        controller.clear();
        assert!(controller.cards.borrow().is_empty());
        assert!(store.documents(space, None).unwrap().is_empty());
        window.close();
    }
}
