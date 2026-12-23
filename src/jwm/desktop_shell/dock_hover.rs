//! A running task lends its identity and stable button rectangle to the WM.
//! Membership, visibility and the lifetime of the preview stay here.
use super::{CONFIG, Jwm};
use crate::backend::api::{Backend, CompositorRect, DockGroupItem, DockGroupPreview};
use crate::backend::common_define::WindowId;
use crate::core::models::{ClientKey, MonitorKey};
use crate::ipc::IpcResponse;
use serde_json::Value;
use slotmap::Key as _;
use std::time::{Duration, Instant};
use xbar_core::{
    BarEdge, DockItemGeometry, MonitorGeometry,
    edge_shell::{RevealMode, panel_geometry},
};

const LEASE: Duration = Duration::from_millis(1800);
const LIMIT: usize = 3;

#[derive(serde::Deserialize)]
struct Request {
    id: u64,
    incarnation: u64,
    geometry: DockItemGeometry,
    visible: bool,
}

pub(super) struct Lease {
    owner: ClientKey,
    monitor: MonitorKey,
    output_id: Option<u64>,
    output_geometry: MonitorGeometry,
    members: Vec<ClientKey>,
    preview: DockGroupPreview,
    pub(super) until: Instant,
}

fn same_app(left: &str, right: &str) -> bool {
    let left = left.trim();
    !left.is_empty()
        && !left.eq_ignore_ascii_case("unknown")
        && left.eq_ignore_ascii_case(right.trim())
}

fn valid_anchor(output: MonitorGeometry, anchor: DockItemGeometry, pointer: (f64, f64)) -> bool {
    let panel = panel_geometry(output, BarEdge::Bottom, true, 1);
    let (x, y) = (i64::from(anchor.x), i64::from(anchor.y));
    let right = x + i64::from(anchor.width);
    let bottom = y + i64::from(anchor.height);
    !anchor.is_empty()
        && x >= i64::from(panel.x) && y >= i64::from(panel.y)
        && right <= i64::from(panel.x) + i64::from(panel.width)
        && bottom <= i64::from(panel.y) + i64::from(panel.height)
        // The shell rounds fractional, density-scaled hit bounds to pixels.
        && pointer.0 >= x as f64 - 1. && pointer.0 < right as f64 + 1.
        && pointer.1 >= y as f64 - 1. && pointer.1 < bottom as f64 + 1.
}

impl Jwm {
    fn dock_group_client(&self, key: ClientKey, monitor: MonitorKey) -> bool {
        self.state.clients.get(key).is_some_and(|client| {
            client.mon == Some(monitor)
                && !client.state.is_hidden
                && !client.state.skip_taskbar
                && self.live_switcher_client(client.win.raw(), key).is_some()
        })
    }

    fn dock_group_members(&self, owner: ClientKey, monitor: MonitorKey) -> Vec<ClientKey> {
        let Some(task) = self.state.clients.get(owner) else {
            return Vec::new();
        };
        let mut group = Vec::with_capacity(LIMIT);
        for &key in &self.state.client_order {
            if self.dock_group_client(key, monitor)
                && (key == owner || same_app(&task.class, &self.state.clients[key].class))
            {
                if group.len() < LIMIT {
                    group.push(key);
                } else if key == owner {
                    // Preserve the two leading peers when hovering a later result.
                    group[LIMIT - 1] = key;
                }
                if group.len() == LIMIT && group.contains(&owner) {
                    break;
                }
            }
        }
        group
    }

    fn can_preview_dock(&self, monitor: MonitorKey) -> bool {
        let cfg = CONFIG.load();
        cfg.desktop_shell_enabled()
            && cfg.desktop_shell_config().mode(BarEdge::Bottom) != RevealMode::Disabled
            && self.desktop_shell.ready
            && self.state.monitors.contains_key(monitor)
            && !self.features.system_ui.is_active()
            && !self.monitor_key_is_locked(monitor)
            && self.monitor_shows_status_bar(monitor)
    }

    pub(super) fn dock_hover_action(
        &mut self,
        backend: &mut dyn Backend,
        monitor: MonitorKey,
        args: &Value,
    ) -> IpcResponse {
        let Ok(req) = serde_json::from_value::<Request>(args.clone()) else {
            return IpcResponse::err("invalid Dock preview");
        };
        if !req.visible {
            // A delayed leave from a previous output or incarnation must not
            // dismiss a newer task that happens to have the same numeric ID.
            if self.desktop_shell.hover.as_ref().is_some_and(|lease| {
                lease.monitor == monitor
                    && lease.owner.data().as_ffi() == req.incarnation
                    && lease.preview.windows[lease.preview.selected].window.raw() == req.id
            }) {
                self.clear_dock_hover(backend);
            }
            return IpcResponse::ok(None);
        }
        let Some(owner) = self.wintoclient(WindowId::from_raw(req.id)) else {
            return IpcResponse::ok(None);
        };
        if owner.data().as_ffi() != req.incarnation
            || !self.can_preview_dock(monitor)
            || !self.dock_group_client(owner, monitor)
        {
            return IpcResponse::ok(None);
        }
        let m = &self.state.monitors[monitor].geometry;
        let output = MonitorGeometry {
            x: m.m_x,
            y: m.m_y,
            width: m.m_w.max(1) as u32,
            height: m.m_h.max(1) as u32,
        };
        let a = req.geometry;
        if !backend
            .input_ops()
            .get_pointer_position()
            .is_ok_and(|pointer| valid_anchor(output, a, pointer))
        {
            return IpcResponse::ok(None);
        }
        let members = self.dock_group_members(owner, monitor);
        let Some(selected) = members.iter().position(|key| *key == owner) else {
            return IpcResponse::ok(None);
        };
        let windows = members
            .iter()
            .map(|&key| {
                let client = &self.state.clients[key];
                let title = if client.name.trim().is_empty() {
                    &client.class
                } else {
                    &client.name
                };
                DockGroupItem {
                    window: client.win,
                    title: title
                        .chars()
                        .take(192)
                        .filter(|ch| !ch.is_control())
                        .collect(),
                }
            })
            .collect();
        let preview = DockGroupPreview {
            anchor: CompositorRect::new(a.x as f32, a.y as f32, a.width as f32, a.height as f32),
            output: CompositorRect::new(
                output.x as f32,
                output.y as f32,
                output.width as f32,
                output.height as f32,
            ),
            windows,
            selected,
        };
        if self
            .desktop_shell
            .hover
            .as_ref()
            .is_none_or(|old| old.preview != preview || old.members != members)
        {
            backend.compositor_set_dock_group(Some(preview.clone()));
        }
        self.desktop_shell.hover = Some(Lease {
            owner,
            monitor,
            output_id: self.state.output_map.get(monitor).map(|output| output.0),
            output_geometry: output,
            members,
            preview,
            until: Instant::now() + LEASE,
        });
        IpcResponse::ok(None)
    }

    fn clear_dock_hover(&mut self, backend: &mut dyn Backend) {
        if self.desktop_shell.hover.take().is_some() {
            backend.compositor_set_dock_group(None);
        }
    }

    pub(crate) fn retire_dock_hover(&mut self, backend: &mut dyn Backend, client: ClientKey) {
        if self
            .desktop_shell
            .hover
            .as_ref()
            .is_some_and(|lease| lease.members.contains(&client))
        {
            self.clear_dock_hover(backend);
        }
    }

    /// Compare current output state directly. No identity synchronization
    /// or inventory allocation is needed on the event-loop tick.
    fn dock_hover_current(&self, lease: &Lease) -> bool {
        let Some(monitor) = self.state.monitors.get(lease.monitor) else {
            return false;
        };
        let geometry = &monitor.geometry;
        let current = MonitorGeometry {
            x: geometry.m_x,
            y: geometry.m_y,
            width: geometry.m_w.max(1) as u32,
            height: geometry.m_h.max(1) as u32,
        };
        let Some(owner) = self.state.clients.get(lease.owner) else {
            return false;
        };
        lease.output_id
            == self
                .state
                .output_map
                .get(lease.monitor)
                .map(|output| output.0)
            && lease.output_geometry == current
            && lease.members.iter().all(|&key| {
                self.dock_group_client(key, lease.monitor)
                    && (key == lease.owner
                        || self
                            .state
                            .clients
                            .get(key)
                            .is_some_and(|peer| same_app(&owner.class, &peer.class)))
            })
    }

    pub(super) fn reconcile_dock_hover(&mut self, backend: &mut dyn Backend, now: Instant) {
        let Some(lease) = self.desktop_shell.hover.as_ref() else {
            return;
        };
        if now >= lease.until
            || !self.can_preview_dock(lease.monitor)
            || !self.dock_hover_current(lease)
        {
            self.clear_dock_hover(backend);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn anchor_must_cover_pointer_inside_the_source_dock() {
        let output = MonitorGeometry {
            x: -1200,
            y: 0,
            width: 1200,
            height: 800,
        };
        let anchor = DockItemGeometry::new(-630, 733, 142, 42);
        assert!(valid_anchor(output, anchor, (-520., 749.)));
        assert!(!valid_anchor(output, anchor, (520., 749.)));
        assert!(!valid_anchor(output, anchor, (-520., 500.)));
        assert!(!valid_anchor(
            output,
            DockItemGeometry {
                width: u32::MAX,
                ..anchor
            },
            (-520., 749.)
        ));
        assert!(!valid_anchor(
            output,
            DockItemGeometry { y: 10, ..anchor },
            (-520., 25.)
        ));
    }
    #[test]
    fn unknown_classes_never_collect_unrelated_windows() {
        assert!(same_app(" Editor", "editor "));
        assert!(!same_app("", ""));
        assert!(!same_app("unknown", "Unknown"));
        assert!(!same_app("Editor", "Editor Plus"));
    }
}

#[cfg(test)]
mod membership_tests {
    use super::*;
    use crate::core::models::WMClient;
    use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

    fn fixture() -> (Jwm, MonitorKey) {
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1280, 800)]);
        let jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test WM");
        let monitor = jwm.state.sel_mon.unwrap();
        (jwm, monitor)
    }

    fn add(jwm: &mut Jwm, monitor: MonitorKey, id: u64, class: &str) -> ClientKey {
        let mut client = WMClient::new(WindowId::from_raw(id));
        client.mon = Some(monitor);
        client.class = class.into();
        client.name = format!("Document {id}");
        client.state.tags = 1;
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        key
    }

    #[test]
    fn lease_rejects_output_replacement_geometry_and_class_changes() {
        let (mut jwm, monitor) = fixture();
        let owner = add(&mut jwm, monitor, 401, "Editor");
        let peer = add(&mut jwm, monitor, 402, "editor");
        let geometry = &jwm.state.monitors[monitor].geometry;
        let output = MonitorGeometry {
            x: geometry.m_x,
            y: geometry.m_y,
            width: geometry.m_w as u32,
            height: geometry.m_h as u32,
        };
        let lease = Lease {
            owner,
            monitor,
            members: vec![owner, peer],
            output_id: jwm.state.output_map.get(monitor).map(|output| output.0),
            output_geometry: output,
            preview: DockGroupPreview {
                anchor: CompositorRect::new(500., 733., 142., 42.),
                output: CompositorRect::new(
                    output.x as f32,
                    output.y as f32,
                    output.width as f32,
                    output.height as f32,
                ),
                windows: vec![DockGroupItem {
                    window: jwm.state.clients[owner].win,
                    title: String::new(),
                }],
                selected: 0,
            },
            until: Instant::now() + LEASE,
        };
        assert!(jwm.dock_hover_current(&lease));
        jwm.state.monitors[monitor].geometry.m_x += 40;
        assert!(!jwm.dock_hover_current(&lease));
        jwm.state.monitors[monitor].geometry.m_x -= 40;
        let old_id = jwm.state.output_map.get(monitor).copied();
        jwm.state
            .output_map
            .insert(monitor, crate::backend::common_define::OutputId(u64::MAX));
        assert!(!jwm.dock_hover_current(&lease));
        if let Some(id) = old_id {
            jwm.state.output_map.insert(monitor, id);
        } else {
            jwm.state.output_map.remove(monitor);
        }
        assert!(jwm.dock_hover_current(&lease));
        jwm.state.clients[peer].class = "Viewer".into();
        assert!(!jwm.dock_hover_current(&lease));
        jwm.state.clients[peer].class = "EDITOR".into();
        assert!(jwm.dock_hover_current(&lease));
        jwm.state.clients[owner].class.clear();
        assert!(!jwm.dock_hover_current(&lease));
    }

    #[test]
    fn peers_are_scoped_to_live_visible_tasks_of_the_same_application() {
        let (mut jwm, monitor) = fixture();
        let owner = add(&mut jwm, monitor, 101, "Editor");
        let peer = add(&mut jwm, monitor, 102, " editor ");
        let other = add(&mut jwm, monitor, 103, "Viewer");
        let off_tag = add(&mut jwm, monitor, 104, "Editor");
        let minimized = add(&mut jwm, monitor, 105, "Editor");
        let skipped = add(&mut jwm, monitor, 106, "Editor");
        jwm.state.clients[off_tag].state.tags = 2;
        jwm.state.clients[minimized].state.is_hidden = true;
        jwm.state.clients[skipped].state.skip_taskbar = true;
        let group = jwm.dock_group_members(owner, monitor);
        assert_eq!(group.len(), 2);
        assert!(group.contains(&owner) && group.contains(&peer));
        for excluded in [other, off_tag, minimized, skipped] {
            assert!(!group.contains(&excluded));
        }
        let num = jwm.state.monitors[monitor].num;
        jwm.features.monitor_lock.lock(num, (0, 0, 1280, 800));
        assert!(jwm.dock_group_members(owner, monitor).is_empty());
        jwm.features.monitor_lock.unlock(num);
        assert_eq!(jwm.dock_group_members(owner, monitor).len(), 2);
    }

    #[test]
    fn every_hovered_member_survives_the_three_preview_limit() {
        let (mut jwm, monitor) = fixture();
        let peers: Vec<_> = (201..207)
            .map(|id| add(&mut jwm, monitor, id, "Editor"))
            .collect();
        for owner in peers {
            let group = jwm.dock_group_members(owner, monitor);
            assert_eq!(group.len(), 3);
            assert!(group.contains(&owner));
            assert!(group.iter().all(|key| jwm.dock_group_client(*key, monitor)));
        }
    }

    #[test]
    fn unknown_classes_stay_individual_and_destroyed_generations_stay_invalid() {
        let (mut jwm, monitor) = fixture();
        for (first, class) in [(301, ""), (303, "unknown")] {
            let a = add(&mut jwm, monitor, first, class);
            let b = add(&mut jwm, monitor, first + 1, class);
            assert_eq!(jwm.dock_group_members(a, monitor), vec![a]);
            assert_eq!(jwm.dock_group_members(b, monitor), vec![b]);
        }
        let original = add(&mut jwm, monitor, 310, "Editor");
        jwm.state.clients.remove(original);
        let replacement = add(&mut jwm, monitor, 310, "Editor");
        assert_ne!(original, replacement);
        assert!(!jwm.dock_group_client(original, monitor));
        assert!(jwm.dock_group_client(replacement, monitor));
        assert!(jwm.dock_group_members(original, monitor).is_empty());
        assert_eq!(
            jwm.dock_group_members(replacement, monitor),
            vec![replacement]
        );
    }
}
