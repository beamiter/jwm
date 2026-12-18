//! Interactive Cairo-rendered Knowledge Graph view for a Knowledge space.

use super::{View, display_path, error_text};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    graph::{EdgeKind, KnowledgeGraph},
    store::{SpaceId, Store},
};
use std::{
    cell::{Cell, RefCell},
    f64::consts::TAU,
    rc::Rc,
};

struct GraphState {
    full: KnowledgeGraph,
    visible: KnowledgeGraph,
    active_doc: Option<String>,
    local_only: bool,
    show_explicit: bool,
    show_wikilink: bool,
    show_tags: bool,
    zoom: f64,
    pan_x: f64,
    pan_y: f64,
    drag_origin: (f64, f64),
    hovered: Option<usize>,
}

impl GraphState {
    fn new(active_doc: Option<String>) -> Self {
        Self {
            full: KnowledgeGraph::default(),
            visible: KnowledgeGraph::default(),
            active_doc,
            local_only: false,
            show_explicit: true,
            show_wikilink: true,
            show_tags: true,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            drag_origin: (0.0, 0.0),
            hovered: None,
        }
    }

    fn rebuild_visible(&mut self) {
        let base = if self.local_only {
            self.active_doc
                .as_deref()
                .map(|id| self.full.local_neighborhood(id))
                .unwrap_or_else(|| self.full.clone())
        } else {
            self.full.clone()
        };
        let edges = base
            .edges
            .into_iter()
            .filter(|edge| match edge.kind {
                EdgeKind::ExplicitLink => self.show_explicit,
                EdgeKind::Wikilink => self.show_wikilink,
                EdgeKind::SharedTag => self.show_tags,
            })
            .collect();
        self.visible = KnowledgeGraph {
            nodes: base.nodes,
            edges,
        };
        self.hovered = None;
    }

    fn node_screen_pos(&self, index: usize, width: f64, height: f64) -> (f64, f64) {
        let node = &self.visible.nodes[index];
        let radius = (width.min(height) * 0.42).max(60.0) * self.zoom;
        let cx = width * 0.5 + self.pan_x;
        let cy = height * 0.5 + self.pan_y;
        (cx + node.x * radius, cy + node.y * radius)
    }

    fn node_radius(&self, index: usize) -> f64 {
        let node = &self.visible.nodes[index];
        let degree = node.incoming + node.outgoing;
        (7.5 + (degree as f64).sqrt() * 3.2).min(20.0)
    }

    fn hit_test(&self, px: f64, py: f64, width: f64, height: f64) -> Option<usize> {
        let mut best: Option<(usize, f64)> = None;
        for i in 0..self.visible.nodes.len() {
            let (nx, ny) = self.node_screen_pos(i, width, height);
            let hit_r = self.node_radius(i) + 6.0;
            let dist = ((px - nx).powi(2) + (py - ny).powi(2)).sqrt();
            if dist <= hit_r && best.is_none_or(|(_, d)| dist < d) {
                best = Some((i, dist));
            }
        }
        best.map(|(idx, _)| idx)
    }
}

pub(super) fn open(view: &Rc<View>) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let Some(state) = view.current() else {
        view.status.set_text("请先打开一个知识空间。");
        return;
    };
    let Some(space) = state.space else {
        view.status.set_text("请先选择知识空间后再查看知识图谱。");
        return;
    };
    let space_title = view.spaces.active_text().unwrap_or_default();
    let active_doc = state.document.clone();

    let window = gtk::Window::builder()
        .title(format!("知识图谱 · {space_title}"))
        .transient_for(&parent)
        .destroy_with_parent(true)
        .default_width(960)
        .default_height(660)
        .build();
    window.set_widget_name("jwm-knowledge-graph");
    crate::browser_chrome::style(&window);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root.set_margin_top(12);
    root.set_margin_bottom(12);
    root.set_margin_start(12);
    root.set_margin_end(12);

    // Top control bar
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let scope_group = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    scope_group.add_css_class("jwm-segmented-control");
    let scope_all = gtk::ToggleButton::with_label("空间全图");
    scope_all.set_widget_name("jwm-knowledge-graph-scope-all");
    scope_all.set_active(true);
    let scope_local = gtk::ToggleButton::with_label("当前资料 1-跳");
    scope_local.set_widget_name("jwm-knowledge-graph-scope-local");
    scope_local.set_group(Some(&scope_all));
    scope_local.set_sensitive(active_doc.is_some());
    scope_group.append(&scope_all);
    scope_group.append(&scope_local);
    bar.append(&scope_group);

    let chip_explicit = gtk::ToggleButton::with_label("显式引用");
    chip_explicit.add_css_class("jwm-knowledge-facet-chip");
    chip_explicit.set_active(true);
    let chip_wikilink = gtk::ToggleButton::with_label("[[标题双链]]");
    chip_wikilink.add_css_class("jwm-knowledge-facet-chip");
    chip_wikilink.set_active(true);
    let chip_tags = gtk::ToggleButton::with_label("#共同标签");
    chip_tags.add_css_class("jwm-knowledge-facet-chip");
    chip_tags.set_active(true);
    bar.append(&chip_explicit);
    bar.append(&chip_wikilink);
    bar.append(&chip_tags);

    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    bar.append(&spacer);

    let zoom_out = gtk::Button::from_icon_name("zoom-out-symbolic");
    zoom_out.set_tooltip_text(Some("缩小图谱"));
    let zoom_reset = gtk::Button::with_label("重置");
    zoom_reset.set_tooltip_text(Some("重置缩放与居中"));
    let zoom_in = gtk::Button::from_icon_name("zoom-in-symbolic");
    zoom_in.set_tooltip_text(Some("放大图谱"));
    let zoom_group = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    zoom_group.add_css_class("jwm-knowledge-toolbar-group");
    zoom_group.append(&zoom_out);
    zoom_group.append(&zoom_reset);
    zoom_group.append(&zoom_in);
    bar.append(&zoom_group);
    root.append(&bar);

    let summary = gtk::Label::builder()
        .label("正在分析文档双链与标签关系…")
        .xalign(0.0)
        .wrap(true)
        .build();
    summary.set_widget_name("jwm-knowledge-graph-summary");
    summary.add_css_class("dim-label");
    root.append(&summary);

    let canvas = gtk::DrawingArea::builder()
        .hexpand(true)
        .vexpand(true)
        .build();
    canvas.set_widget_name("jwm-knowledge-graph-canvas");
    canvas.add_css_class("jwm-knowledge-reader-surface");
    root.append(&canvas);

    let footer = gtk::Label::builder()
        .label("提示：拖拽平移 · 滚轮缩放 · 点击任意节点直接在主阅读器中打开该资料")
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    footer.set_widget_name("jwm-knowledge-graph-detail");
    footer.add_css_class("dim-label");
    root.append(&footer);

    window.set_child(Some(&root));

    let graph_state = Rc::new(RefCell::new(GraphState::new(active_doc)));
    let cancel = Cancellation::default();
    let abort = cancel.clone();
    window.connect_destroy(move |_| abort.cancel());

    // Escape closes graph window
    let keys = gtk::EventControllerKey::new();
    let weak_win = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape
            && let Some(win) = weak_win.upgrade()
        {
            win.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(keys);

    // Draw function
    {
        let st = graph_state.clone();
        canvas.set_draw_func(move |area, cr, w, h| {
            let state = st.borrow();
            let width = f64::from(w);
            let height = f64::from(h);
            #[allow(deprecated)]
            let fg = area.style_context().color();
            let fg_r = f64::from(fg.red());
            let fg_g = f64::from(fg.green());
            let fg_b = f64::from(fg.blue());

            if state.visible.nodes.is_empty() {
                cr.set_source_rgba(fg_r, fg_g, fg_b, 0.55);
                cr.set_font_size(14.0);
                cr.move_to(24.0, 40.0);
                let _ = cr
                    .show_text("当前空间暂无已收藏资料，收藏 Markdown / PDF 后即可生成关系图谱。");
                return;
            }

            let hovered = state.hovered;
            let is_connected = |idx: usize| -> bool {
                let Some(h) = hovered else { return true };
                if idx == h {
                    return true;
                }
                state
                    .visible
                    .edges
                    .iter()
                    .any(|e| (e.from == h && e.to == idx) || (e.to == h && e.from == idx))
            };

            // Draw edges
            for edge in &state.visible.edges {
                let (x1, y1) = state.node_screen_pos(edge.from, width, height);
                let (x2, y2) = state.node_screen_pos(edge.to, width, height);
                let emphasized = hovered.is_none_or(|h| edge.from == h || edge.to == h);
                let alpha = if emphasized { 0.68 } else { 0.12 };
                match edge.kind {
                    EdgeKind::ExplicitLink => {
                        cr.set_dash(&[], 0.0);
                        cr.set_line_width(if emphasized { 2.0 } else { 1.1 });
                        cr.set_source_rgba(0.24, 0.54, 0.96, alpha);
                    }
                    EdgeKind::Wikilink => {
                        cr.set_dash(&[], 0.0);
                        cr.set_line_width(if emphasized { 1.8 } else { 1.0 });
                        cr.set_source_rgba(0.22, 0.72, 0.48, alpha);
                    }
                    EdgeKind::SharedTag => {
                        cr.set_dash(&[4.0, 4.0], 0.0);
                        cr.set_line_width(1.2);
                        cr.set_source_rgba(0.86, 0.60, 0.16, alpha * 0.85);
                    }
                }
                cr.move_to(x1, y1);
                cr.line_to(x2, y2);
                let _ = cr.stroke();

                // Directional arrow for explicit & wikilink edges
                if edge.kind != EdgeKind::SharedTag {
                    let dx = x2 - x1;
                    let dy = y2 - y1;
                    let len = (dx * dx + dy * dy).sqrt();
                    let target_r = state.node_radius(edge.to) + 3.0;
                    if len > target_r + 12.0 {
                        let ux = dx / len;
                        let uy = dy / len;
                        let tip_x = x2 - ux * target_r;
                        let tip_y = y2 - uy * target_r;
                        let arrow = 6.5;
                        cr.set_dash(&[], 0.0);
                        cr.move_to(tip_x, tip_y);
                        cr.line_to(tip_x - ux * arrow - uy * 3.5, tip_y - uy * arrow + ux * 3.5);
                        cr.line_to(tip_x - ux * arrow + uy * 3.5, tip_y - uy * arrow - ux * 3.5);
                        cr.close_path();
                        let _ = cr.fill();
                    }
                }
            }
            cr.set_dash(&[], 0.0);

            // Draw nodes & labels
            for (i, node) in state.visible.nodes.iter().enumerate() {
                let (x, y) = state.node_screen_pos(i, width, height);
                let r = state.node_radius(i);
                let is_active = state.active_doc.as_deref() == Some(node.document_id.as_str());
                let is_hovered = hovered == Some(i);
                let connected = is_connected(i);
                let alpha = if connected { 1.0 } else { 0.24 };

                if is_active || is_hovered {
                    cr.arc(x, y, r + 5.0, 0.0, TAU);
                    cr.set_source_rgba(0.24, 0.54, 0.96, if is_hovered { 0.30 } else { 0.18 });
                    let _ = cr.fill();
                }

                cr.arc(x, y, r, 0.0, TAU);
                if is_active {
                    cr.set_source_rgba(0.24, 0.54, 0.96, alpha);
                } else if node.incoming + node.outgoing > 0 {
                    cr.set_source_rgba(0.32, 0.68, 0.56, alpha);
                } else {
                    cr.set_source_rgba(fg_r, fg_g, fg_b, 0.42 * alpha);
                }
                let _ = cr.fill_preserve();
                cr.set_line_width(if is_hovered { 2.0 } else { 1.0 });
                cr.set_source_rgba(fg_r, fg_g, fg_b, 0.35 * alpha);
                let _ = cr.stroke();

                // Node title label
                cr.set_font_size(if is_active || is_hovered { 12.5 } else { 11.0 });
                cr.set_source_rgba(fg_r, fg_g, fg_b, if connected { 0.88 } else { 0.22 });
                let short = truncate_label(&node.title, 24);
                if let Ok(extents) = cr.text_extents(&short) {
                    cr.move_to(x - extents.width() * 0.5, y + r + 14.0);
                    let _ = cr.show_text(&short);
                }
            }
        });
    }

    // Mouse hover
    {
        let motion = gtk::EventControllerMotion::new();
        let st = graph_state.clone();
        let area = canvas.downgrade();
        let detail = footer.downgrade();
        motion.connect_motion(move |_, x, y| {
            let Some(area) = area.upgrade() else { return };
            let mut state = st.borrow_mut();
            let hit = state.hit_test(x, y, f64::from(area.width()), f64::from(area.height()));
            if state.hovered != hit {
                state.hovered = hit;
                if let Some(detail) = detail.upgrade() {
                    if let Some(idx) = hit {
                        let node = &state.visible.nodes[idx];
                        let tags = if node.tags.is_empty() {
                            String::new()
                        } else {
                            format!(" · 标签: {}", node.tags.join(", "))
                        };
                        detail.set_text(&format!(
                            "{}（入链 {} / 出链 {}）· {}{tags}",
                            node.title,
                            node.incoming,
                            node.outgoing,
                            display_path(&node.path)
                        ));
                    } else {
                        detail.set_text(
                            "提示：拖拽平移 · 滚轮缩放 · 点击任意节点直接在主阅读器中打开该资料",
                        );
                    }
                }
                area.queue_draw();
            }
        });
        canvas.add_controller(motion);
    }

    // Pan drag
    {
        let drag = gtk::GestureDrag::new();
        let st = graph_state.clone();
        drag.connect_drag_begin(move |_, _, _| {
            let mut state = st.borrow_mut();
            state.drag_origin = (state.pan_x, state.pan_y);
        });
        let st = graph_state.clone();
        let area = canvas.downgrade();
        drag.connect_drag_update(move |_, dx, dy| {
            let mut state = st.borrow_mut();
            state.pan_x = state.drag_origin.0 + dx;
            state.pan_y = state.drag_origin.1 + dy;
            if let Some(area) = area.upgrade() {
                area.queue_draw();
            }
        });
        canvas.add_controller(drag);
    }

    // Click node to open in main Knowledge reader
    {
        let click = gtk::GestureClick::new();
        let st = graph_state.clone();
        let area = canvas.downgrade();
        let view_weak = Rc::downgrade(view);
        let moved = Rc::new(Cell::new(false));
        let moved_down = moved.clone();
        click.connect_pressed(move |_, _, _, _| moved_down.set(false));
        click.connect_released(move |_, _, x, y| {
            if moved.get() {
                return;
            }
            let Some(area) = area.upgrade() else { return };
            let doc_id = {
                let state = st.borrow();
                state
                    .hit_test(x, y, f64::from(area.width()), f64::from(area.height()))
                    .map(|idx| state.visible.nodes[idx].document_id.clone())
            };
            if let (Some(doc_id), Some(view)) = (doc_id, view_weak.upgrade()) {
                view.set_browse_mode(false);
                view.open_document(Some(doc_id), false);
            }
        });
        canvas.add_controller(click);
    }

    // Scroll zoom
    {
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let st = graph_state.clone();
        let area = canvas.downgrade();
        scroll.connect_scroll(move |_, _, dy| {
            let mut state = st.borrow_mut();
            let factor = if dy < 0.0 { 1.12 } else { 0.89 };
            state.zoom = (state.zoom * factor).clamp(0.4, 3.5);
            if let Some(area) = area.upgrade() {
                area.queue_draw();
            }
            glib::Propagation::Stop
        });
        canvas.add_controller(scroll);
    }

    // Filter & zoom controls
    let refresh_view = {
        let st = graph_state.clone();
        let area = canvas.downgrade();
        let summary = summary.downgrade();
        Rc::new(move || {
            let mut state = st.borrow_mut();
            state.rebuild_visible();
            if let Some(summary) = summary.upgrade() {
                summary.set_text(&format!(
                    "已显示 {} 份资料 · {} 条关联（蓝=显式引用 / 绿=[[标题双链]] / 黄=#共同标签）",
                    state.visible.nodes.len(),
                    state.visible.edges.len()
                ));
            }
            if let Some(area) = area.upgrade() {
                area.queue_draw();
            }
        })
    };
    {
        let st = graph_state.clone();
        let refresh = refresh_view.clone();
        scope_local.connect_toggled(move |btn| {
            st.borrow_mut().local_only = btn.is_active();
            refresh();
        });
    }
    for (chip, kind) in [
        (&chip_explicit, EdgeKind::ExplicitLink),
        (&chip_wikilink, EdgeKind::Wikilink),
        (&chip_tags, EdgeKind::SharedTag),
    ] {
        let st = graph_state.clone();
        let refresh = refresh_view.clone();
        chip.connect_toggled(move |btn| {
            let mut state = st.borrow_mut();
            match kind {
                EdgeKind::ExplicitLink => state.show_explicit = btn.is_active(),
                EdgeKind::Wikilink => state.show_wikilink = btn.is_active(),
                EdgeKind::SharedTag => state.show_tags = btn.is_active(),
            }
            drop(state);
            refresh();
        });
    }
    {
        let st = graph_state.clone();
        let area = canvas.downgrade();
        zoom_in.connect_clicked(move |_| {
            let mut state = st.borrow_mut();
            state.zoom = (state.zoom * 1.2).clamp(0.4, 3.5);
            if let Some(area) = area.upgrade() {
                area.queue_draw();
            }
        });
    }
    {
        let st = graph_state.clone();
        let area = canvas.downgrade();
        zoom_out.connect_clicked(move |_| {
            let mut state = st.borrow_mut();
            state.zoom = (state.zoom / 1.2).clamp(0.4, 3.5);
            if let Some(area) = area.upgrade() {
                area.queue_draw();
            }
        });
    }
    {
        let st = graph_state.clone();
        let area = canvas.downgrade();
        zoom_reset.connect_clicked(move |_| {
            let mut state = st.borrow_mut();
            state.zoom = 1.0;
            state.pan_x = 0.0;
            state.pan_y = 0.0;
            if let Some(area) = area.upgrade() {
                area.queue_draw();
            }
        });
    }

    window.present();

    // Load graph asynchronously off the GTK thread
    let worker_cancel = cancel.clone();
    let st = graph_state.clone();
    let summary_weak = summary.downgrade();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || build_graph(space, &worker_cancel)).await;
        if cancel.check().is_err() {
            return;
        }
        match result {
            Ok(Ok(graph)) => {
                st.borrow_mut().full = graph;
                refresh_view();
            }
            Ok(Err(message)) => {
                if let Some(summary) = summary_weak.upgrade() {
                    summary.set_text(&message);
                }
            }
            Err(_) => {
                if let Some(summary) = summary_weak.upgrade() {
                    summary.set_text("构建知识图谱失败。");
                }
            }
        }
    });
}

fn build_graph(space: SpaceId, cancel: &Cancellation) -> Result<KnowledgeGraph, String> {
    let store = Store::from_environment().map_err(error_text)?;
    KnowledgeGraph::build(&store, space, cancel).map_err(error_text)
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_owned()
    } else {
        let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}
