//! Controls over the independently verified, currently displayed snapshots.
use super::*;
use crate::knowledge_ui::{media_stream, source_browser::tools::DifferencePane};
use std::{cell::Cell, time::Duration};

pub(super) struct Controls {
    page: gtk::Box,
    sides: [Side; 2],
    media: gtk::Box,
    play: gtk::Button,
    seek: gtk::Scale,
    rate: gtk::ComboBoxText,
    scroll: gtk::CheckButton,
    diff: gtk::ToggleButton,
    difference: Rc<DifferencePane>,
    columns: gtk::Paned,
    status: gtk::Label,
    timer: RefCell<Option<glib::SourceId>>,
    open: Cell<bool>,
    updating: Cell<bool>,
    scroll_busy: Cell<bool>,
    positions: Cell<[f64; 2]>,
    text_pair: RefCell<Option<[String; 2]>>,
}

impl Controls {
    pub(super) fn new(sides: [Side; 2], columns: &gtk::Paned) -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let scroll = gtk::CheckButton::with_label("同步报告滚动");
        scroll.set_widget_name("jwm-knowledge-compare-scroll-lock");
        scroll.set_active(true);
        actions.append(&scroll);
        let diff = gtk::ToggleButton::with_label("内容差异");
        diff.set_widget_name("jwm-knowledge-comparison-difference");
        diff.set_sensitive(false);
        actions.append(&diff);
        let status = gtk::Label::new(Some("差异比较使用当前已验证的预览内容（长文件可能截断）。"));
        status.set_wrap(true);
        actions.append(&status);
        page.append(&actions);
        let media = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        media.set_widget_name("jwm-knowledge-compare-media-controls");
        let play = gtk::Button::with_label("同步播放");
        play.set_widget_name("jwm-knowledge-compare-sync-play");
        media.append(&play);
        let restart = gtk::Button::with_label("从头同步播放");
        restart.set_widget_name("jwm-knowledge-compare-restart");
        media.append(&restart);
        let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.05);
        seek.set_widget_name("jwm-knowledge-compare-timeline");
        seek.set_hexpand(true);
        media.append(&seek);
        let rate = media_stream::rate_selector("jwm-knowledge-compare-rate");
        media.append(&rate);
        media.set_sensitive(false);
        page.append(&media);
        let difference = DifferencePane::new();
        difference.widget().set_visible(false);
        // The difference is a sibling of the split previews; hiding it retains both previews.
        let controls = Rc::new(Self {
            page,
            sides,
            media,
            play,
            seek,
            rate,
            scroll,
            diff,
            difference,
            columns: columns.clone(),
            status,
            timer: RefCell::default(),
            open: Cell::new(true),
            updating: Cell::new(false),
            scroll_busy: Cell::new(false),
            positions: Cell::new([0.0; 2]),
            text_pair: RefCell::default(),
        });
        let weak = Rc::downgrade(&controls);
        controls.play.connect_clicked(move |_| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            if let Some(pair) = c.pair() {
                if pair.iter().any(|s| s.is_playing()) {
                    for s in pair {
                        s.pause();
                    }
                } else {
                    let t = pair[0].timestamp().min(c.duration());
                    for s in pair {
                        if s.is_seekable() {
                            s.seek(t);
                        }
                        s.play();
                    }
                }
            }
        });
        let weak = Rc::downgrade(&controls);
        restart.connect_clicked(move |_| {
            if let Some(c) = weak.upgrade() {
                if let Some(pair) = c.pair() {
                    for s in pair {
                        if s.is_seekable() {
                            s.seek(0);
                        }
                        s.play();
                    }
                }
            }
        });
        let weak = Rc::downgrade(&controls);
        controls.seek.connect_value_changed(move |scale| {
            let Some(c) = weak.upgrade().filter(|c| !c.updating.get()) else {
                return;
            };
            if let Some(pair) = c.pair() {
                for s in pair {
                    if s.is_seekable() {
                        s.seek((scale.value() * 1_000_000.0) as i64);
                    }
                }
            }
        });
        let weak = Rc::downgrade(&controls);
        controls.rate.connect_changed(move |selector| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            let rate = selector
                .active_id()
                .and_then(|s| s.parse().ok())
                .unwrap_or(1.0);
            if let Some(pair) = c.pair() {
                for s in pair {
                    if let Err(e) = media_stream::set_rate(&s, rate) {
                        c.status.set_text(&e);
                    }
                }
            }
        });
        let weak = Rc::downgrade(&controls);
        controls.diff.connect_toggled(move |toggle| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            let active = toggle.is_active();
            if active {
                if let (Some(left), Some(right)) = (c.sides[0].text(), c.sides[1].text()) {
                    c.difference.show_texts(&left, &right);
                } else if let (Some(left), Some(right)) =
                    (c.sides[0].texture(), c.sides[1].texture())
                {
                    c.difference.show_textures(&left, &right);
                }
            }
            c.columns.set_sensitive(!active);
            c.columns.set_can_target(!active);
            c.difference.widget().set_visible(active);
            if active {
                if let Some(pair) = c.pair() {
                    for s in pair {
                        s.pause();
                    }
                }
            }
        });
        let weak = Rc::downgrade(&controls);
        let timer = glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(c) = weak.upgrade().filter(|c| c.open.get()) else {
                return glib::ControlFlow::Break;
            };
            c.update();
            glib::ControlFlow::Continue
        });
        controls.timer.replace(Some(timer));
        controls
    }
    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }
    pub(super) fn difference_widget(&self) -> &gtk::Stack {
        self.difference.widget()
    }
    pub(super) fn close(&self) {
        self.open.set(false);
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
        self.difference.cancel();
        if let Some(pair) = self.pair() {
            for s in pair {
                s.pause();
            }
        }
    }
    fn pair(&self) -> Option<[gtk::MediaStream; 2]> {
        Some([self.sides[0].stream()?, self.sides[1].stream()?])
    }
    fn duration(&self) -> i64 {
        self.pair()
            .map(|p| p[0].duration().min(p[1].duration()))
            .unwrap_or(0)
            .max(0)
    }
    fn update(self: &Rc<Self>) {
        let pair = self.pair();
        self.media.set_visible(pair.is_some());
        self.media.set_sensitive(
            pair.as_ref()
                .is_some_and(|p| p.iter().all(|s| s.is_prepared() && s.error().is_none())),
        );
        if let Some(pair) = pair {
            self.updating.set(true);
            self.seek
                .set_range(0.0, (self.duration() as f64 / 1_000_000.0).max(0.01));
            self.seek
                .set_value(pair[0].timestamp() as f64 / 1_000_000.0);
            self.play.set_label(if pair.iter().any(|s| s.is_playing()) {
                "同步暂停"
            } else {
                "同步播放"
            });
            self.updating.set(false);
            // Keep the follower aligned without disrupting an outstanding seek.
            if pair.iter().all(|s| s.is_playing() && !s.is_seeking())
                && pair[1].is_seekable()
                && (pair[0].timestamp() - pair[1].timestamp()).abs() > 200_000
            {
                pair[1].seek(pair[0].timestamp().min(self.duration()));
            }
        }
        if self.text_pair.borrow().is_none() {
            if let (Some(a), Some(b)) = (self.sides[0].text(), self.sides[1].text()) {
                self.text_pair.replace(Some([a, b]));
            }
        }
        self.diff.set_sensitive(
            self.text_pair.borrow().is_some()
                || self.sides.iter().all(|side| side.texture().is_some()),
        );
        if !self.scroll.is_active() || self.scroll_busy.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Some(c) = weak.upgrade() else {
                return;
            };
            let mut positions = [0.0; 2];
            for (i, side) in c.sides.iter().enumerate() {
                let web = side.web();
                let web_position = if let Some(web) = web {
                    web.comparison_scroll_fraction().await
                } else {
                    None
                };
                positions[i] = web_position
                    .unwrap_or_else(|| side.adjustment().map(|a| fraction(&a)).unwrap_or(0.0));
            }
            if !c.open.get() {
                c.scroll_busy.set(false);
                return;
            }
            let old = c.positions.get();
            let changed = (0..2).find(|i| (positions[*i] - old[*i]).abs() > 0.002);
            if let Some(i) = changed {
                let j = 1 - i;
                if let Some(a) = c.sides[j].adjustment() {
                    a.set_value(
                        a.lower() + positions[i] * (a.upper() - a.page_size() - a.lower()).max(0.0),
                    );
                }
                if let Some(web) = c.sides[j].web() {
                    web.comparison_scroll_to(positions[i]).await;
                }
                positions[j] = positions[i];
            }
            c.positions.set(positions);
            c.scroll_busy.set(false);
        });
    }
}
fn fraction(a: &gtk::Adjustment) -> f64 {
    ((a.value() - a.lower()) / (a.upper() - a.page_size() - a.lower()).max(1.0)).clamp(0.0, 1.0)
}
