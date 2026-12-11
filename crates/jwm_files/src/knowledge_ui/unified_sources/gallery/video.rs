//! One visible-page SSH poster decoder and one muted pointer preview.
use super::*;
use crate::knowledge_ui::{
    media_stream::Stream,
    remote_sources::media::{self, GalleryRelay},
};
use std::time::Instant;

const HOVER_DELAY: Duration = Duration::from_millis(220);
const POSTER_TIMEOUT: Duration = Duration::from_secs(6);

struct Playing {
    stream: Stream,
    _relay: GalleryRelay,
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
    space: SpaceId,
    root: RemoteLocation,
    target: RemoteLocation,
    visual: glib::WeakRef<gtk::Stack>,
    picture: glib::WeakRef<gtk::Picture>,
    surface: gtk::Picture,
    entered: Cell<Option<Instant>>,
    poster: RefCell<Option<gdk::Texture>>,
    playing: RefCell<Option<Playing>>,
    pending: RefCell<Option<gio::Cancellable>>,
    epoch: Cell<u64>,
    failed: Cell<bool>,
    verifying: Cell<bool>,
    verify_cancel: RefCell<Option<gio::Cancellable>>,
}
impl Card {
    fn visible(&self, viewport: &gtk::ScrolledWindow) -> bool {
        self.visual
            .upgrade()
            .filter(|v| v.is_mapped())
            .and_then(|v| v.compute_bounds(viewport))
            .is_some_and(|b| b.y() < viewport.height() as f32 && b.y() + b.height() > 0.0)
    }
    fn stop(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
        if let Some(cancel) = self.pending.take() {
            cancel.cancel();
        }
        if let Some(cancel) = self.verify_cancel.take() {
            cancel.cancel();
        }
        self.verifying.set(false);
        self.playing.take();
        self.surface.set_paintable(None::<&gdk::Paintable>);
        if let Some(visual) = self.visual.upgrade() {
            visual.set_visible_child_name(if self.poster.borrow().is_some() {
                "thumbnail"
            } else {
                "icon"
            });
        }
    }
    fn fail(&self) {
        self.failed.set(true);
        self.poster.take();
        if let Some(picture) = self.picture.upgrade() {
            picture.set_paintable(None::<&gdk::Paintable>);
        }
        self.stop();
    }
    async fn verify(&self, cancel: &gio::Cancellable) -> Result<(), String> {
        remote_sources::verify_saved_root(self.space, &self.root).await?;
        marks::verify(
            &marks::Target {
                root: self.root.clone(),
                location: self.target.clone(),
                kind: RemoteEntryKind::File,
            },
            cancel,
        )
        .await
    }
    fn start(self: &Rc<Self>, owner: &Rc<Controller>, hover: bool) {
        if self.failed.get() || self.pending.borrow().is_some() || self.playing.borrow().is_some() {
            return;
        }
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        let controller = Rc::downgrade(owner);
        let (space, root, target) = (self.space, self.root.clone(), self.target.clone());
        glib::spawn_future_local(async move {
            let result = glib::future_with_timeout(
                Duration::from_secs(12),
                media::gallery_relay(space, &root, &target, &cancel),
            )
            .await;
            let (Some(card), Some(controller)) = (
                weak.upgrade().filter(|c| c.epoch.get() == epoch),
                controller.upgrade(),
            ) else {
                cancel.cancel();
                return;
            };
            card.pending.take();
            let Ok(Ok((relay, url))) = result else {
                cancel.cancel();
                card.fail();
                return;
            };
            if !card.visible(&controller.viewport) || (hover && card.entered.get().is_none()) {
                cancel.cancel();
                return;
            }
            let Ok(stream) = Stream::for_thumbnail_uri(&url) else {
                card.fail();
                return;
            };
            stream.set_muted(true);
            stream.set_loop(hover);
            if hover {
                card.surface.set_paintable(Some(&stream));
                if let Some(v) = card.visual.upgrade() {
                    v.set_visible_child_name("hover");
                }
                stream.play();
            }
            card.playing.replace(Some(Playing {
                stream,
                _relay: relay,
                hover,
                started: Instant::now(),
                sought: false,
                checked: Instant::now(),
            }));
        });
    }
    fn finish_poster(self: &Rc<Self>, texture: gdk::Texture) {
        self.stop();
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        glib::spawn_future_local(async move {
            let Some(card) = weak.upgrade().filter(|c| c.epoch.get() == epoch) else {
                return;
            };
            let verified = glib::future_with_timeout(Duration::from_secs(8), card.verify(&cancel))
                .await
                .is_ok_and(|r| r.is_ok());
            if card.epoch.get() != epoch {
                return;
            }
            card.pending.take();
            if !verified {
                cancel.cancel();
                card.fail();
                return;
            }
            card.poster.replace(Some(texture.clone()));
            if let Some(p) = card.picture.upgrade() {
                p.set_paintable(Some(&texture));
            }
            if let Some(v) = card.visual.upgrade() {
                v.set_visible_child_name("thumbnail");
            }
        });
    }
}

pub(super) struct Controller {
    viewport: gtk::ScrolledWindow,
    cards: RefCell<Vec<Rc<Card>>>,
    timer: RefCell<Option<glib::SourceId>>,
}
impl Controller {
    pub(super) fn new(viewport: &gtk::ScrolledWindow) -> Rc<Self> {
        let c = Rc::new(Self {
            viewport: viewport.clone(),
            cards: RefCell::default(),
            timer: RefCell::default(),
        });
        let weak = Rc::downgrade(&c);
        viewport.connect_unmap(move |_| {
            if let Some(c) = weak.upgrade() {
                c.stop_all();
            }
        });
        c
    }
    pub(super) fn add(
        self: &Rc<Self>,
        space: SpaceId,
        root: RemoteLocation,
        target: RemoteLocation,
        visual: &gtk::Stack,
        picture: &gtk::Picture,
    ) {
        let surface = gtk::Picture::builder()
            .can_shrink(true)
            .hexpand(true)
            .alternative_text("SSH 视频静音悬停预览")
            .build();
        surface.set_widget_name("jwm-knowledge-unified-video-hover");
        visual.add_named(&surface, Some("hover"));
        picture.set_widget_name("jwm-knowledge-unified-video-poster");
        let card = Rc::new(Card {
            space,
            root,
            target,
            visual: visual.downgrade(),
            picture: picture.downgrade(),
            surface,
            entered: Cell::new(None),
            poster: RefCell::default(),
            playing: RefCell::default(),
            pending: RefCell::default(),
            epoch: Cell::default(),
            failed: Cell::default(),
            verifying: Cell::default(),
            verify_cancel: RefCell::default(),
        });
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(&card);
        motion.connect_enter(move |_, _, _| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            if gtk::Settings::default().is_some_and(|s| s.is_gtk_enable_animations()) {
                c.failed.set(false);
                c.entered.set(Some(Instant::now()));
            }
        });
        let weak = Rc::downgrade(&card);
        motion.connect_leave(move |_| {
            if let Some(c) = weak.upgrade() {
                c.entered.set(None);
                c.stop();
            }
        });
        visual.add_controller(motion);
        self.cards.borrow_mut().push(card);
    }
    pub(super) fn begin(self: &Rc<Self>) {
        if self.timer.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.timer.replace(Some(glib::timeout_add_local(
            Duration::from_millis(80),
            move || {
                let Some(c) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                c.tick();
                glib::ControlFlow::Continue
            },
        )));
    }
    pub(super) fn clear(&self) {
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
        self.stop_all();
        self.cards.borrow_mut().clear();
    }
    fn stop_all(&self) {
        for c in self.cards.borrow().iter() {
            c.entered.set(None);
            c.stop();
        }
    }
    fn tick(self: &Rc<Self>) {
        if !self.viewport.is_mapped() {
            return;
        }
        let cards = self.cards.borrow();
        let hovered = cards.iter().find(|c| {
            c.visible(&self.viewport) && c.entered.get().is_some_and(|t| t.elapsed() >= HOVER_DELAY)
        });
        for card in cards.iter() {
            let wrong_hover = hovered.is_some_and(|h| !Rc::ptr_eq(card, h))
                || (card.playing.borrow().as_ref().is_some_and(|p| p.hover) && hovered.is_none());
            if !card.visible(&self.viewport) || wrong_hover {
                card.entered.set(None);
                card.stop();
            }
        }
        if let Some(card) = hovered {
            if card.playing.borrow().as_ref().is_some_and(|p| !p.hover) {
                card.stop();
            }
            card.start(self, true);
        }
        for card in cards.iter() {
            let mut texture = None;
            let mut failed = false;
            let mut verify = false;
            {
                let mut playing = card.playing.borrow_mut();
                if let Some(p) = playing.as_mut() {
                    if p.stream.error().is_some() {
                        failed = true;
                    } else if !p.hover {
                        if p.stream.is_prepared() && p.stream.is_seekable() && !p.sought {
                            p.sought = true;
                            p.stream.seek(350_000.min(p.stream.duration() / 10));
                        } else if p.sought && !p.stream.is_seeking() {
                            texture = local::video::poster(&self.viewport, &p.stream);
                        }
                        if p.started.elapsed() > POSTER_TIMEOUT {
                            failed = true;
                        }
                    } else if p.checked.elapsed() > Duration::from_secs(1)
                        && !card.verifying.replace(true)
                    {
                        p.checked = Instant::now();
                        verify = true;
                    }
                }
            }
            if failed {
                card.fail();
            } else if let Some(texture) = texture {
                card.finish_poster(texture);
            }
            if verify {
                let weak = Rc::downgrade(card);
                let epoch = card.epoch.get();
                glib::spawn_future_local(async move {
                    let Some(card) = weak.upgrade().filter(|c| c.epoch.get() == epoch) else {
                        return;
                    };
                    let cancel = gio::Cancellable::new();
                    card.verify_cancel.replace(Some(cancel.clone()));
                    let valid =
                        glib::future_with_timeout(Duration::from_secs(6), card.verify(&cancel))
                            .await
                            .is_ok_and(|r| r.is_ok());
                    if card.epoch.get() != epoch {
                        return;
                    }
                    card.verify_cancel.take();
                    card.verifying.set(false);
                    if !valid {
                        cancel.cancel();
                        card.fail();
                    }
                });
            }
        }
        // Hover owns the only SSH decoder. Otherwise lazily warm one visible poster.
        let poster_slot_free = hovered.is_none()
            && !cards
                .iter()
                .any(|c| c.pending.borrow().is_some() || c.playing.borrow().is_some());
        if poster_slot_free
            && let Some(card) = cards.iter().find(|c| {
                c.visible(&self.viewport)
                    && !c.failed.get()
                    && c.poster.borrow().is_none()
                    && c.entered.get().is_none()
            })
        {
            card.start(self, false);
        }
    }
}
impl Drop for Controller {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests;
