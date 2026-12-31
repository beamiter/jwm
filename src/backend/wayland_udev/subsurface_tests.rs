//! Drive wl_subsurface requests over a real connection. None of the scene
//! changes under test include pointer motion, new buffers or explicit damage.

use crate::backend::wayland_udev::image_copy_capture::{
    authority_tests::{App, sized_shm_buffer_file},
    wire_test_client::{Client, Server},
};
use smithay::reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface};
use smithay::wayland::compositor::{Barrier, CompositorHandler, add_blocker};

struct Child {
    surface: u32,
    role: u32,
    subcompositor: u32,
    _pixels: std::fs::File,
}

impl Child {
    fn new(server: &mut Server, client: &mut Client, parent: u32) -> Self {
        let compositor = client.bind("wl_compositor", 6);
        let subcompositor = client.bind("wl_subcompositor", 1);
        let surface = client.new_id();
        client.request(compositor, 0, &[surface]);
        let role = client.new_id();
        client.request(subcompositor, 1, &[role, surface, parent]);
        let (buffer, pixels) = sized_shm_buffer_file(server, client, [0xff; 4], 5, 4);
        client.request(surface, 1, &[buffer, 0, 0]);
        client.request(surface, 6, &[]);
        Self {
            surface,
            role,
            subcompositor,
            _pixels: pixels,
        }
    }
}

fn surface_at(server: &Server, x: f64, y: f64) -> WlSurface {
    server.state.surface_under((x, y).into()).unwrap().1
}

fn hit(server: &Server, x: f64, y: f64) -> u32 {
    surface_at(server, x, y).id().protocol_id()
}

fn mapped_child() -> (Server, App, Child) {
    let mut server = Server::new();
    let mut app = App::with_size_color(&mut server, [0xff; 4], 40, 30);
    let child = Child::new(&mut server, &mut app.client, app.surface);
    app.client.request(app.surface, 6, &[]);
    server.roundtrip();
    assert_eq!(hit(&server, 1., 1.), child.surface);
    server.state.needs_redraw = false;
    (server, app, child)
}

#[test]
fn motion_latches_only_on_parent_commit_in_both_sync_modes() {
    for desynchronized in [false, true] {
        let (mut server, mut app, child) = mapped_child();
        let c = &mut app.client;
        if desynchronized {
            c.request(child.role, 5, &[]);
        }
        c.request(child.role, 1, &[4, 2]);
        c.request(child.role, 1, &[9, 7]);
        if desynchronized {
            c.request(child.surface, 6, &[]);
        }
        server.roundtrip();
        assert!(!server.state.needs_redraw);
        assert_eq!(hit(&server, 1., 1.), child.surface);

        c.request(app.surface, 6, &[]);
        server.roundtrip();
        assert!(server.state.needs_redraw);
        assert_eq!(hit(&server, 1., 1.), app.surface);
        assert_eq!(hit(&server, 10., 8.), child.surface);

        server.state.needs_redraw = false;
        c.request(child.role, 1, &[9, 7]);
        c.request(child.surface, 6, &[]);
        c.request(app.surface, 6, &[]);
        server.roundtrip();
        assert_eq!(hit(&server, 10., 8.), child.surface);
        assert!(
            !server.state.needs_redraw,
            "unchanged offsets must stay idle"
        );
    }
}

#[test]
fn stacking_changes_hits_and_repaints_at_parent_commit() {
    let (mut server, mut app, first) = mapped_child();
    let c = &mut app.client;
    let second = Child::new(&mut server, c, app.surface);
    c.request(app.surface, 6, &[]);
    server.roundtrip();
    assert_eq!(hit(&server, 1., 1.), second.surface);
    server.state.needs_redraw = false;
    c.request(second.role, 3, &[app.surface]); // below the parent
    c.request(first.role, 2, &[second.surface]); // above the second, still below the parent
    server.roundtrip();
    assert_eq!(hit(&server, 1., 1.), second.surface);
    assert!(!server.state.needs_redraw);
    c.request(app.surface, 6, &[]);
    server.roundtrip();
    assert_eq!(hit(&server, 1., 1.), app.surface);
    assert!(server.state.needs_redraw);

    // Leave a hole for input at the left edge of the parent. The first
    // eligible surface below it must win only inside that hole.
    let compositor = c.bind("wl_compositor", 6);
    let region = c.new_id();
    c.request(compositor, 1, &[region]);
    c.request(region, 1, &[3, 0, 37, 30]);
    c.request(app.surface, 5, &[region]);
    c.request(app.surface, 6, &[]);
    server.roundtrip();
    assert_eq!(hit(&server, 1., 1.), first.surface);
    assert_eq!(hit(&server, 4., 1.), app.surface);
    c.request(app.surface, 5, &[0]);

    server.state.needs_redraw = false;
    c.request(first.role, 2, &[app.surface]);
    c.request(first.role, 3, &[app.surface]); // restore the original stack
    c.request(app.surface, 6, &[]);
    server.roundtrip();
    assert!(!server.state.needs_redraw);
    c.request(second.role, 2, &[app.surface]);
    c.request(app.surface, 6, &[]);
    server.roundtrip();
    assert_eq!(hit(&server, 1., 1.), second.surface);
    assert!(server.state.needs_redraw);
}

#[test]
fn destroying_a_mapped_surface_or_just_its_role_repaints_immediately() {
    for role_first in [true, false] {
        let (mut server, mut app, child) = mapped_child();
        let (first, second) = if role_first {
            (child.role, child.surface)
        } else {
            (child.surface, child.role)
        };
        app.client.request(first, 0, &[]);
        server.roundtrip();
        assert!(server.state.needs_redraw);
        assert_eq!(hit(&server, 1., 1.), app.surface);
        server.state.needs_redraw = false;
        app.client.request(second, 0, &[]);
        server.roundtrip();
        assert!(!server.state.needs_redraw);
    }
}

fn release(server: &mut Server, parent: &WlSurface, barrier: &Barrier) {
    barrier.signal();
    let client = parent.client().unwrap();
    let dh = server.display.handle();
    server
        .state
        .client_compositor_state(&client)
        .blocker_cleared(&mut server.state, &dh);
}

#[test]
fn blocked_parent_keeps_the_committed_layout_separate_from_later_requests() {
    let (mut server, mut app, child) = mapped_child();
    let parent = surface_at(&server, 30., 20.);
    let barrier = Barrier::new(false);
    add_blocker(&parent, barrier.clone());
    let c = &mut app.client;
    c.request(child.role, 1, &[9, 7]);
    c.request(app.surface, 6, &[]);
    c.request(child.role, 1, &[16, 13]);
    c.request(child.role, 3, &[app.surface]);
    server.roundtrip();
    assert_eq!(hit(&server, 1., 1.), child.surface);
    assert!(!server.state.needs_redraw);
    release(&mut server, &parent, &barrier);
    assert_eq!(hit(&server, 10., 8.), child.surface);
    assert!(server.state.needs_redraw);
    c.request(app.surface, 6, &[]);
    server.roundtrip();
    assert_eq!(hit(&server, 10., 8.), app.surface);
    assert_eq!(hit(&server, 17., 14.), app.surface);
    c.request(child.role, 2, &[app.surface]);
    c.request(app.surface, 6, &[]);
    server.roundtrip();
    assert_eq!(hit(&server, 17., 14.), child.surface);
}

#[test]
fn queued_state_cannot_affect_a_recreated_role_on_the_same_surface() {
    let (mut server, mut app, child) = mapped_child();
    // Keep another child on the parent so the pending transaction still has
    // a live placement to apply when the original child loses its role.
    let other = Child::new(&mut server, &mut app.client, app.surface);
    app.client.request(app.surface, 6, &[]);
    server.roundtrip();
    let parent = surface_at(&server, 30., 20.);
    let barrier = Barrier::new(false);
    add_blocker(&parent, barrier.clone());
    let c = &mut app.client;
    c.request(other.role, 1, &[22, 11]);
    c.request(child.role, 1, &[9, 7]);
    c.request(child.role, 3, &[app.surface]);
    c.request(app.surface, 6, &[]);
    c.request(child.role, 0, &[]);
    let role = c.new_id();
    c.request(child.subcompositor, 1, &[role, child.surface, app.surface]);
    server.roundtrip();
    release(&mut server, &parent, &barrier);
    assert_eq!(hit(&server, 1., 1.), child.surface);
    assert_eq!(hit(&server, 10., 8.), app.surface);
    assert_eq!(hit(&server, 23., 12.), other.surface);
}

#[test]
fn synchronized_parent_only_latches_requests_made_before_its_own_commit() {
    let (mut server, mut app, child) = mapped_child();
    let c = &mut app.client;
    let grandchild = Child::new(&mut server, c, child.surface);
    c.request(grandchild.role, 1, &[1, 1]);
    c.request(child.surface, 6, &[]);
    c.request(grandchild.role, 1, &[9, 7]);
    c.request(app.surface, 6, &[]);
    server.roundtrip();
    assert_eq!(hit(&server, 2., 2.), grandchild.surface);
    assert_eq!(hit(&server, 10., 8.), app.surface);
    c.request(child.surface, 6, &[]);
    server.roundtrip();
    assert_eq!(hit(&server, 2., 2.), grandchild.surface);
    c.request(app.surface, 6, &[]);
    server.roundtrip();
    assert_eq!(hit(&server, 2., 2.), child.surface);
    assert_eq!(hit(&server, 10., 8.), grandchild.surface);
}
