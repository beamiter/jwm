//! Exercise the actual xdg_toplevel requests without a compositor or a display.
use super::*;
use crate::remote::clipboard_policy::{label, viewer_notice};
use std::io::Read;

fn viewer() -> (WaylandViewer, UnixStream) {
    let (client, peer) = UnixStream::pair().unwrap();
    peer.set_nonblocking(true).unwrap();
    let conn = Connection::from_socket(client).unwrap();
    let queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let registry = conn.display().get_registry(&qh, ());
    let mut state = State::new(160, 120);
    state.compositor = Some(registry.bind(1, 4, &qh, ()));
    state.wm = Some(registry.bind(2, 1, &qh, ()));
    let role = ViewerSurface::create(&state, &qh, "Main");
    let viewer = WaylandViewer {
        registry,
        conn,
        queue,
        state,
        role,
        base_title: "Side".into(),
        pointer_title_status: None,
        token: 0,
        slot_identity: 0,
        upload_scratch: Box::default(),
        last_frame: None,
        #[cfg(feature = "remote-h264")]
        last_native: None,
        write_pending: Default::default(),
        #[cfg(feature = "backend-wayland-udev")]
        popup_presentation: Default::default(),
    };
    (viewer, peer)
}

// The client has already flushed and is the only writer. No server events,
// events from other windows or presentation callbacks can trigger a redraw.
fn titles(peer: &mut UnixStream, v: &WaylandViewer) -> Vec<String> {
    let mut bytes = Vec::new();
    assert_eq!(
        peer.read_to_end(&mut bytes).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let top = &v.role.toplevel;
    let mut result = Vec::new();
    let mut data = bytes.as_slice();
    while !data.is_empty() {
        let word = |offset| u32::from_ne_bytes(data[offset..offset + 4].try_into().unwrap());
        let header = word(4);
        let len = (header >> 16) as usize;
        assert!(len >= 8 && len <= data.len());
        if word(0) == top.id().protocol_id()
            && xdg_toplevel::XdgToplevel::interface().requests[header as u16 as usize].name
                == "set_title"
        {
            let end = 12 + word(8) as usize;
            assert!(end <= len && data[end - 1] == 0);
            result.push(std::str::from_utf8(&data[12..end - 1]).unwrap().to_owned());
        }
        data = &data[len..];
    }
    result
}

#[test]
fn clipboard_title_flushes_once_before_idle_without_a_new_frame() {
    let (mut v, mut peer) = viewer();
    v.prepare_wait().unwrap();
    assert_eq!(titles(&mut peer, &v), ["Main"]);
    v.state.desktop = Some(Box::default());
    v.state.source_change = Some(SourceChange {
        started: Instant::now(),
        accepted: true,
    });
    let grant = (7, 1);
    v.desktop_clipboard_scope(true, label(grant.0, grant.1), viewer_notice((7, 3), grant));
    v.publish_desktop_title();
    v.prepare_wait().unwrap();
    let initial = titles(&mut peer, &v);
    assert_eq!(initial.len(), 1);
    assert!(initial[0].contains("to host") && initial[0].contains("Switching to Side"));

    v.desktop_clipboard_activity(Some("copy not shared: too large".into()));
    v.prepare_wait().unwrap();
    let rejected = titles(&mut peer, &v);
    assert_eq!(rejected.len(), 1);
    assert!(rejected[0].ends_with("copy not shared: too large"));

    // One turn can collect the shortcut, activity clear and both confirmations.
    v.desktop_clipboard_policy(
        "restricting to text + images, to host; confirmation pending".into(),
    );
    v.desktop_clipboard_activity(None);
    v.desktop_clipboard_scope(
        true,
        "text + images, to host; restriction confirmed".into(),
        None,
    );
    v.prepare_wait().unwrap();
    let update = titles(&mut peer, &v);
    assert_eq!(update.len(), 1);
    assert!(update[0].contains("Switching to Side"));
    assert!(update[0].ends_with("Clipboard text + images, to host; restriction confirmed"));
    v.prepare_wait().unwrap();
    assert!(titles(&mut peer, &v).is_empty());
    v.source_presented(2);
    v.prepare_wait().unwrap();
    let shown = titles(&mut peer, &v);
    assert_eq!(shown.len(), 1);
    assert!(!shown[0].contains("Switching"));
    assert!(shown[0].ends_with("restriction confirmed"));
}
