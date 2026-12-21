//! Interactive GSK/Pango-rendered Knowledge Graph view for a Knowledge space.

use super::{View, display_path, error_text};
use gtk4::{self as gtk, gdk, gio, glib, graphene, pango, prelude::*, subclass::prelude::*};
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

const CLUSTER_PALETTE: [(f64, f64, f64); 8] = [
    (0.32, 0.68, 0.56), // teal
    (0.24, 0.54, 0.96), // blue
    (0.55, 0.36, 0.96), // violet
    (0.92, 0.45, 0.24), // orange
    (0.86, 0.30, 0.52), // rose
    (0.16, 0.72, 0.78), // cyan
    (0.74, 0.62, 0.16), // amber
    (0.42, 0.74, 0.30), // green
];

struct GraphState {
    full: KnowledgeGraph,
    visible: KnowledgeGraph,
    adjacency: Vec<Vec<usize>>,
    active_doc: Option<String>,
    local_only: bool,
    hide_orphans: bool,
    filter_query: String,
    show_explicit: bool,
    show_wikilink: bool,
    show_tags: bool,
    zoom: f64,
    pan_x: f64,
    pan_y: f64,
    pointer: (f64, f64),
    drag_origin: (f64, f64),
    dragging_node: Option<(usize, f64, f64)>,
    hovered: Option<usize>,
}

impl GraphState {
    fn new(active_doc: Option<String>) -> Self {
        Self {
            full: KnowledgeGraph::default(),
            visible: KnowledgeGraph::default(),
            adjacency: Vec::new(),
            active_doc,
            local_only: false,
            hide_orphans: false,
            filter_query: String::new(),
            show_explicit: true,
            show_wikilink: true,
            show_tags: true,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            pointer: (0.0, 0.0),
            drag_origin: (0.0, 0.0),
            dragging_node: None,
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
        let filtered_edges: Vec<_> = base
            .edges
            .into_iter()
            .filter(|edge| match edge.kind {
                EdgeKind::ExplicitLink => self.show_explicit,
                EdgeKind::Wikilink => self.show_wikilink,
                EdgeKind::SharedTag => self.show_tags,
            })
            .collect();

        // Compute visible degree under current edge filters
        let mut degree = vec![0usize; base.nodes.len()];
        for e in &filtered_edges {
            degree[e.from] += 1;
            degree[e.to] += 1;
        }
        let needle = self.filter_query.trim().to_lowercase();
        let mut keep = vec![false; base.nodes.len()];
        for (i, node) in base.nodes.iter().enumerate() {
            if self.hide_orphans && degree[i] == 0 {
                continue;
            }
            if !needle.is_empty() {
                let title_hit = node.title.to_lowercase().contains(&needle);
                let tag_hit = node.tags.iter().any(|t| t.to_lowercase().contains(&needle));
                let path_hit = node.path.to_string_lossy().to_lowercase().contains(&needle);
                if !(title_hit || tag_hit || path_hit) {
                    continue;
                }
            }
            keep[i] = true;
        }

        let mut remap = vec![None; base.nodes.len()];
        let mut nodes = Vec::new();
        for (old_idx, node) in base.nodes.into_iter().enumerate() {
            if keep[old_idx] {
                remap[old_idx] = Some(nodes.len());
                nodes.push(node);
            }
        }
        let mut edges = Vec::new();
        let mut adjacency = vec![Vec::new(); nodes.len()];
        for mut edge in filtered_edges {
            if let (Some(from), Some(to)) = (remap[edge.from], remap[edge.to]) {
                edge.from = from;
                edge.to = to;
                adjacency[from].push(to);
                adjacency[to].push(from);
                edges.push(edge);
            }
        }
        for neighbors in &mut adjacency {
            neighbors.sort_unstable();
            neighbors.dedup();
        }
        self.visible = KnowledgeGraph {
            nodes,
            edges,
            broken_links: base.broken_links,
        };
        self.adjacency = adjacency;
        self.hovered = None;
        self.dragging_node = None;
    }

    fn scale_radius(&self, width: f64, height: f64) -> f64 {
        (width.min(height) * 0.42).max(60.0) * self.zoom
    }

    fn node_screen_pos(&self, index: usize, width: f64, height: f64) -> (f64, f64) {
        let node = &self.visible.nodes[index];
        let radius = self.scale_radius(width, height);
        let cx = width * 0.5 + self.pan_x;
        let cy = height * 0.5 + self.pan_y;
        (cx + node.x * radius, cy + node.y * radius)
    }

    fn node_radius(&self, index: usize) -> f64 {
        let node = &self.visible.nodes[index];
        let degree = node.incoming + node.outgoing;
        (7.5 + (degree as f64).sqrt() * 3.2).min(20.0)
    }

    fn is_neighbor(&self, a: usize, b: usize) -> bool {
        a == b
            || self
                .adjacency
                .get(a)
                .is_some_and(|list| list.binary_search(&b).is_ok())
    }

    fn hit_test(&self, px: f64, py: f64, width: f64, height: f64) -> Option<usize> {
        let mut best: Option<(usize, f64)> = None;
        for i in 0..self.visible.nodes.len() {
            let (nx, ny) = self.node_screen_pos(i, width, height);
            let hit_r = self.node_radius(i) + 6.0;
            let dist = (px - nx).hypot(py - ny);
            if dist <= hit_r && best.is_none_or(|(_, d)| dist < d) {
                best = Some((i, dist));
            }
        }
        best.map(|(idx, _)| idx)
    }

    fn zoom_at(&mut self, factor: f64, anchor_x: f64, anchor_y: f64, width: f64, height: f64) {
        let old_zoom = self.zoom;
        let new_zoom = (old_zoom * factor).clamp(0.35, 4.0);
        if (new_zoom - old_zoom).abs() < 1e-6 {
            return;
        }
        let ratio = new_zoom / old_zoom;
        let cx = width * 0.5 + self.pan_x;
        let cy = height * 0.5 + self.pan_y;
        let new_cx = anchor_x - (anchor_x - cx) * ratio;
        let new_cy = anchor_y - (anchor_y - cy) * ratio;
        self.pan_x = new_cx - width * 0.5;
        self.pan_y = new_cy - height * 0.5;
        self.zoom = new_zoom;
    }
}

mod canvas_imp {
    use super::*;

    #[derive(Default)]
    pub struct GraphCanvas {
        pub(super) state: RefCell<Option<Rc<RefCell<GraphState>>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for GraphCanvas {
        const NAME: &'static str = "JwmKnowledgeGraphCanvas";
        type Type = super::GraphCanvas;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for GraphCanvas {}

    impl WidgetImpl for GraphCanvas {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let widget = self.obj();
            let width = f64::from(widget.width());
            let height = f64::from(widget.height());
            if width <= 1.0 || height <= 1.0 {
                return;
            }
            let Some(state_rc) = self.state.borrow().clone() else {
                return;
            };
            let state = state_rc.borrow();
            #[allow(deprecated)]
            let fg = widget.style_context().color();
            let fg_r = f64::from(fg.red());
            let fg_g = f64::from(fg.green());
            let fg_b = f64::from(fg.blue());

            if state.visible.nodes.is_empty() {
                let msg = if state.full.nodes.is_empty() {
                    "当前空间暂无已收藏资料，收藏 Markdown / PDF 后即可生成关系图谱。"
                } else {
                    "当前筛选条件下没有匹配的图谱节点。"
                };
                let layout = widget.create_pango_layout(Some(msg));
                let mut desc = pango::FontDescription::new();
                desc.set_size(11 * pango::SCALE);
                layout.set_font_description(Some(&desc));
                snapshot.save();
                snapshot.translate(&graphene::Point::new(24.0, 28.0));
                snapshot.append_layout(
                    &layout,
                    &gdk::RGBA::new(fg.red(), fg.green(), fg.blue(), 0.65),
                );
                snapshot.restore();
                return;
            }

            let bounds = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
            let cr = snapshot.append_cairo(&bounds);
            let hovered = state.hovered;

            // 1. Draw edges
            for edge in &state.visible.edges {
                let (x1, y1) = state.node_screen_pos(edge.from, width, height);
                let (x2, y2) = state.node_screen_pos(edge.to, width, height);
                let emphasized = hovered.is_none_or(|h| edge.from == h || edge.to == h);
                let alpha = if emphasized { 0.68 } else { 0.10 };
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

                if edge.kind != EdgeKind::SharedTag {
                    let dx = x2 - x1;
                    let dy = y2 - y1;
                    let len = dx.hypot(dy);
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

            // 2. Draw node circles
            for (i, node) in state.visible.nodes.iter().enumerate() {
                let (x, y) = state.node_screen_pos(i, width, height);
                let r = state.node_radius(i);
                let is_active = state.active_doc.as_deref() == Some(node.document_id.as_str());
                let is_hovered = hovered == Some(i);
                let connected = hovered.is_none_or(|h| state.is_neighbor(h, i));
                let alpha = if connected { 1.0 } else { 0.22 };

                if is_active || is_hovered {
                    cr.arc(x, y, r + 5.0, 0.0, TAU);
                    cr.set_source_rgba(0.24, 0.54, 0.96, if is_hovered { 0.30 } else { 0.18 });
                    let _ = cr.fill();
                }

                cr.arc(x, y, r, 0.0, TAU);
                if is_active {
                    cr.set_source_rgba(0.24, 0.54, 0.96, alpha);
                } else if node.cluster > 0 {
                    let (cr_r, cr_g, cr_b) =
                        CLUSTER_PALETTE[(node.cluster - 1) % CLUSTER_PALETTE.len()];
                    cr.set_source_rgba(cr_r, cr_g, cr_b, alpha);
                } else {
                    cr.set_source_rgba(fg_r, fg_g, fg_b, 0.42 * alpha);
                }
                let _ = cr.fill_preserve();
                cr.set_line_width(if is_hovered { 2.0 } else { 1.0 });
                cr.set_source_rgba(fg_r, fg_g, fg_b, 0.35 * alpha);
                let _ = cr.stroke();
            }
            drop(cr);

            // 3. Draw crisp Pango/HarfBuzz labels via GSK snapshot (full CJK/HiDPI support)
            let show_all_labels = state.visible.nodes.len() <= 80 || state.zoom >= 1.25;
            for (i, node) in state.visible.nodes.iter().enumerate() {
                let is_active = state.active_doc.as_deref() == Some(node.document_id.as_str());
                let is_hovered = hovered == Some(i);
                let connected = hovered.is_none_or(|h| state.is_neighbor(h, i));
                let show_label = show_all_labels
                    || is_active
                    || is_hovered
                    || (hovered.is_some() && connected)
                    || node.incoming + node.outgoing >= 2;
                if !show_label {
                    continue;
                }
                let (x, y) = state.node_screen_pos(i, width, height);
                let r = state.node_radius(i);
                if x < -140.0 || x > width + 140.0 || y < -40.0 || y > height + 40.0 {
                    continue;
                }
                let short = truncate_label(&node.title, 26);
                let layout = widget.create_pango_layout(Some(&short));
                let mut desc = pango::FontDescription::new();
                desc.set_size((if is_active || is_hovered { 10 } else { 9 }) * pango::SCALE);
                if is_active || is_hovered {
                    desc.set_weight(pango::Weight::Semibold);
                }
                layout.set_font_description(Some(&desc));
                let (lw, _) = layout.pixel_size();
                let label_alpha = if connected { 0.90 } else { 0.22 };
                snapshot.save();
                snapshot.translate(&graphene::Point::new(
                    (x - f64::from(lw) * 0.5) as f32,
                    (y + r + 4.0) as f32,
                ));
                snapshot.append_layout(
                    &layout,
                    &gdk::RGBA::new(fg.red(), fg.green(), fg.blue(), label_alpha),
                );
                snapshot.restore();
            }
        }
    }
}

glib::wrapper! {
    pub struct GraphCanvas(ObjectSubclass<canvas_imp::GraphCanvas>)
        @extends gtk::Widget,
        @implements gtk::Buildable, gtk::ConstraintTarget;
}

impl GraphCanvas {
    fn new(state: Rc<RefCell<GraphState>>) -> Self {
        let obj: Self = glib::Object::new();
        obj.imp().state.replace(Some(state));
        obj.set_hexpand(true);
        obj.set_vexpand(true);
        obj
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
        .default_width(980)
        .default_height(680)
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
    let chip_orphans = gtk::ToggleButton::with_label("隐藏孤立节点");
    chip_orphans.add_css_class("jwm-knowledge-facet-chip");
    chip_orphans.set_active(false);
    bar.append(&chip_explicit);
    bar.append(&chip_wikilink);
    bar.append(&chip_tags);
    bar.append(&chip_orphans);

    let search_entry = gtk::SearchEntry::builder()
        .placeholder_text("筛选节点/标签…")
        .hexpand(true)
        .build();
    search_entry.set_widget_name("jwm-knowledge-graph-filter");
    bar.append(&search_entry);

    let zoom_out = gtk::Button::from_icon_name("zoom-out-symbolic");
    zoom_out.set_tooltip_text(Some("缩小图谱"));
    crate::browser_chrome::accessible_text(&zoom_out, "缩小图谱", None);
    let zoom_reset = gtk::Button::with_label("重置");
    zoom_reset.set_tooltip_text(Some("重置缩放与居中"));
    let zoom_in = gtk::Button::from_icon_name("zoom-in-symbolic");
    zoom_in.set_tooltip_text(Some("放大图谱"));
    crate::browser_chrome::accessible_text(&zoom_in, "放大图谱", None);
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

    let graph_state = Rc::new(RefCell::new(GraphState::new(active_doc)));
    let canvas = GraphCanvas::new(graph_state.clone());
    canvas.set_widget_name("jwm-knowledge-graph-canvas");
    canvas.add_css_class("jwm-knowledge-reader-surface");
    root.append(&canvas);

    let footer = gtk::Label::builder()
        .label("提示：拖拽空白平移 · 拖拽节点调整位置 · 滚轮以指针为中心缩放 · 点击节点在主阅读器中打开")
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    footer.set_widget_name("jwm-knowledge-graph-detail");
    footer.add_css_class("dim-label");
    root.append(&footer);

    window.set_child(Some(&root));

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

    // Mouse hover + pointer tracking
    {
        let motion = gtk::EventControllerMotion::new();
        let st = graph_state.clone();
        let area = canvas.downgrade();
        let detail = footer.downgrade();
        motion.connect_motion(move |_, x, y| {
            let Some(area) = area.upgrade() else { return };
            let mut state = st.borrow_mut();
            state.pointer = (x, y);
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
                            "提示：拖拽空白平移 · 拖拽节点调整位置 · 滚轮以指针为中心缩放 · 点击节点在主阅读器中打开",
                        );
                    }
                }
                area.queue_draw();
            }
        });
        canvas.add_controller(motion);
    }

    // Shared drag-movement guard so panning/repositioning never accidentally opens a node
    let moved = Rc::new(Cell::new(false));

    // Pan canvas OR drag individual node
    {
        let drag = gtk::GestureDrag::new();
        let st = graph_state.clone();
        let area = canvas.downgrade();
        let moved_begin = moved.clone();
        drag.connect_drag_begin(move |_, start_x, start_y| {
            moved_begin.set(false);
            let mut state = st.borrow_mut();
            state.drag_origin = (state.pan_x, state.pan_y);
            state.dragging_node = area.upgrade().and_then(|a| {
                let hit = state.hit_test(
                    start_x,
                    start_y,
                    f64::from(a.width()),
                    f64::from(a.height()),
                )?;
                let node = &state.visible.nodes[hit];
                Some((hit, node.x, node.y))
            });
        });
        let st = graph_state.clone();
        let area = canvas.downgrade();
        let moved_update = moved.clone();
        drag.connect_drag_update(move |_, dx, dy| {
            if dx.hypot(dy) > 4.0 {
                moved_update.set(true);
            }
            let Some(area) = area.upgrade() else { return };
            let mut state = st.borrow_mut();
            if let Some((idx, orig_x, orig_y)) = state.dragging_node {
                let radius = state
                    .scale_radius(f64::from(area.width()), f64::from(area.height()))
                    .max(1.0);
                let new_x = orig_x + dx / radius;
                let new_y = orig_y + dy / radius;
                let doc_id = state.visible.nodes.get(idx).map(|n| n.document_id.clone());
                if let Some(node) = state.visible.nodes.get_mut(idx) {
                    node.x = new_x;
                    node.y = new_y;
                }
                if let Some(doc_id) = doc_id
                    && let Some(full_node) = state
                        .full
                        .nodes
                        .iter_mut()
                        .find(|n| n.document_id == doc_id)
                {
                    full_node.x = new_x;
                    full_node.y = new_y;
                }
            } else {
                state.pan_x = state.drag_origin.0 + dx;
                state.pan_y = state.drag_origin.1 + dy;
            }
            area.queue_draw();
        });
        let st = graph_state.clone();
        drag.connect_drag_end(move |_, _, _| {
            st.borrow_mut().dragging_node = None;
        });
        canvas.add_controller(drag);
    }

    // Filter & zoom controls
    let refresh_view = {
        let st = graph_state.clone();
        let area = canvas.downgrade();
        let summary = summary.downgrade();
        Rc::new(move || {
            let mut state = st.borrow_mut();
            state.rebuild_visible();
            let orphans = state.full.orphan_count();
            let broken = state.full.broken_links.len();
            if let Some(summary) = summary.upgrade() {
                let extra = match (orphans > 0, broken > 0) {
                    (true, true) => format!(" · 孤立 {orphans} · 未解析双链 {broken}"),
                    (true, false) => format!(" · 孤立 {orphans}"),
                    (false, true) => format!(" · 未解析双链 {broken}"),
                    (false, false) => String::new(),
                };
                summary.set_text(&format!(
                    "已显示 {}/{} 份资料 · {} 条关联（蓝=显式引用 / 绿=[[标题双链]] / 黄=#共同标签）{extra}",
                    state.visible.nodes.len(),
                    state.full.nodes.len(),
                    state.visible.edges.len()
                ));
            }
            if let Some(area) = area.upgrade() {
                area.queue_draw();
            }
        })
    };

    // Click node to open in main Knowledge reader & follow active node
    {
        let click = gtk::GestureClick::new();
        let st = graph_state.clone();
        let area = canvas.downgrade();
        let view_weak = Rc::downgrade(view);
        let moved_click = moved.clone();
        let scope_local_weak = scope_local.downgrade();
        let refresh = refresh_view.clone();
        click.connect_released(move |_, _, x, y| {
            if moved_click.get() {
                return;
            }
            let Some(area) = area.upgrade() else { return };
            let doc_id = {
                let state = st.borrow();
                state
                    .hit_test(x, y, f64::from(area.width()), f64::from(area.height()))
                    .map(|idx| state.visible.nodes[idx].document_id.clone())
            };
            if let Some(doc_id) = doc_id {
                let local_mode = {
                    let mut state = st.borrow_mut();
                    state.active_doc = Some(doc_id.clone());
                    state.local_only
                };
                if let Some(btn) = scope_local_weak.upgrade() {
                    btn.set_sensitive(true);
                }
                if local_mode {
                    refresh();
                } else {
                    area.queue_draw();
                }
                if let Some(view) = view_weak.upgrade() {
                    view.set_browse_mode(false);
                    view.open_document(Some(doc_id), false);
                }
            }
        });
        canvas.add_controller(click);
    }

    // Cursor-centered scroll zoom
    {
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let st = graph_state.clone();
        let area = canvas.downgrade();
        scroll.connect_scroll(move |_, _, dy| {
            let Some(area) = area.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let mut state = st.borrow_mut();
            let factor = if dy < 0.0 { 1.12 } else { 0.89 };
            let (px, py) = state.pointer;
            state.zoom_at(
                factor,
                px,
                py,
                f64::from(area.width()),
                f64::from(area.height()),
            );
            area.queue_draw();
            glib::Propagation::Stop
        });
        canvas.add_controller(scroll);
    }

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
        let refresh = refresh_view.clone();
        chip_orphans.connect_toggled(move |btn| {
            st.borrow_mut().hide_orphans = btn.is_active();
            refresh();
        });
    }
    {
        let st = graph_state.clone();
        let refresh = refresh_view.clone();
        search_entry.connect_search_changed(move |entry| {
            st.borrow_mut().filter_query = entry.text().to_string();
            refresh();
        });
    }
    {
        let st = graph_state.clone();
        let area = canvas.downgrade();
        zoom_in.connect_clicked(move |_| {
            if let Some(area) = area.upgrade() {
                let w = f64::from(area.width());
                let h = f64::from(area.height());
                st.borrow_mut().zoom_at(1.2, w * 0.5, h * 0.5, w, h);
                area.queue_draw();
            }
        });
    }
    {
        let st = graph_state.clone();
        let area = canvas.downgrade();
        zoom_out.connect_clicked(move |_| {
            if let Some(area) = area.upgrade() {
                let w = f64::from(area.width());
                let h = f64::from(area.height());
                st.borrow_mut().zoom_at(1.0 / 1.2, w * 0.5, h * 0.5, w, h);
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
