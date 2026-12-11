//! Controls over the independently verified, currently displayed snapshots.
use super::*;
use crate::knowledge_ui::source_browser::tools::{DifferencePane, MediaCompareControls};
use std::{cell::Cell, time::Duration};

pub(super) struct Controls {
    page: gtk::Box,
    sides: [Side; 2],
    media: Rc<MediaCompareControls>,
    scroll: gtk::CheckButton,
    diff: gtk::ToggleButton,
    difference: Rc<DifferencePane>,
    columns: gtk::Paned,
    timer: RefCell<Option<glib::SourceId>>,
    open: Cell<bool>,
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
        let sources = sides.clone().map(|side| {
            Box::new(move || side.stream()) as Box<dyn Fn() -> Option<gtk::MediaStream>>
        });
        let media = MediaCompareControls::from_sources(sources);
        page.append(media.widget());
        let difference = DifferencePane::new();
        difference.widget().set_visible(false);
        // The difference is a sibling of the split previews; hiding it retains both previews.
        let controls = Rc::new(Self {
            page,
            sides,
            media,
            scroll,
            diff,
            difference,
            columns: columns.clone(),
            timer: RefCell::default(),
            open: Cell::new(true),
            scroll_busy: Cell::new(false),
            positions: Cell::new([0.0; 2]),
            text_pair: RefCell::default(),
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
            c.media.set_visible(!active);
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
        self.media.close();
    }
    fn update(self: &Rc<Self>) {
        self.media.refresh_streams();
        let needs_text_pair = self.text_pair.borrow().is_none();
        if needs_text_pair && let (Some(a), Some(b)) = (self.sides[0].text(), self.sides[1].text())
        {
            self.text_pair.replace(Some([a, b]));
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
