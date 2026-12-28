//! Fetch both ICCCM focus properties before either reply is awaited.
use crate::backend::error::BackendError;
use crate::backend::x11::wm::{
    focus::{FocusProperties, WM_HINTS_ITEMS, WM_PROTOCOL_ITEMS},
    wm_take_focus_message,
};
use x11rb::{
    connection::Connection,
    protocol::xproto::{self, ConnectionExt},
};

pub(super) fn query<C: Connection>(
    conn: &C,
    window: u32,
    protocols: u32,
    take_focus: u32,
) -> Result<FocusProperties, BackendError> {
    let hints = conn.get_property(
        false,
        window,
        xproto::AtomEnum::WM_HINTS,
        xproto::AtomEnum::WM_HINTS,
        0,
        WM_HINTS_ITEMS,
    )?;
    let protocols = conn.get_property(
        false,
        window,
        protocols,
        xproto::AtomEnum::ATOM,
        0,
        WM_PROTOCOL_ITEMS,
    )?;
    conn.flush()?;
    // Consume both replies. A failed individual property has the same neutral
    // meaning as get_wm_hints/send_take_focus on a disappeared or malformed client.
    let hints: smallvec::SmallVec<[u32; 20]> = hints
        .reply()
        .ok()
        .and_then(|reply| reply.value32().map(|values| values.collect()))
        .unwrap_or_default();
    // Typical clients advertise only a few protocols. Longer prefixes spill
    // normally while retaining the same 1024-atom read limit.
    let protocols: smallvec::SmallVec<[u32; 8]> = protocols
        .reply()
        .ok()
        .and_then(|reply| reply.value32().map(|values| values.collect()))
        .unwrap_or_default();
    Ok(FocusProperties::decode(&hints, &protocols, take_focus))
}

pub(super) fn send<C: Connection>(
    conn: &C,
    window: u32,
    protocols: u32,
    take_focus: u32,
) -> Result<(), BackendError> {
    let event = xproto::ClientMessageEvent::new(
        32,
        window,
        protocols,
        wm_take_focus_message(take_focus, x11rb::CURRENT_TIME),
    );
    conn.send_event(false, window, xproto::EventMask::NO_EVENT, event)?;
    conn.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::{protocol::Event, wrapper::ConnectionExt as _};

    #[test]
    fn native_focus_properties_pipeline_preserves_icccm_models() {
        let server = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = x11rb::connect(Some(server.name())).unwrap();
        let root = conn.setup().roots[screen].root;
        let atom = |name: &[u8]| conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
        let protocols = atom(b"WM_PROTOCOLS");
        let take_focus = atom(b"WM_TAKE_FOCUS");
        let window = conn.generate_id().unwrap();
        conn.create_window(
            0,
            window,
            root,
            2,
            3,
            40,
            50,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            0,
            &xproto::CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(window).unwrap().check().unwrap();
        let put_hints = |data: &[u32]| {
            conn.change_property32(
                xproto::PropMode::REPLACE,
                window,
                xproto::AtomEnum::WM_HINTS,
                xproto::AtomEnum::WM_HINTS,
                data,
            )
            .unwrap()
            .check()
            .unwrap()
        };
        let put_protocols = |data: &[u32]| {
            conn.change_property32(
                xproto::PropMode::REPLACE,
                window,
                protocols,
                xproto::AtomEnum::ATOM,
                data,
            )
            .unwrap()
            .check()
            .unwrap()
        };
        // Reuse one live window and change both properties between negotiations.
        for (input, take) in [(true, false), (true, true), (false, true), (false, false)] {
            put_hints(&[1, u32::from(input)]);
            put_protocols(if take {
                std::slice::from_ref(&take_focus)
            } else {
                &[]
            });
            let properties = query(&conn, window, protocols, take_focus).unwrap();
            assert_eq!(
                properties,
                FocusProperties {
                    wants_input: input,
                    take_focus: take
                }
            );
            conn.set_input_focus(xproto::InputFocus::POINTER_ROOT, root, 0u32)
                .unwrap()
                .check()
                .unwrap();
            if properties.wants_input {
                conn.set_input_focus(xproto::InputFocus::PARENT, window, 0u32)
                    .unwrap()
                    .check()
                    .unwrap();
            }
            if properties.take_focus {
                send(&conn, window, protocols, take_focus).unwrap();
            }
            assert_eq!(
                conn.get_input_focus().unwrap().reply().unwrap().focus,
                if input { window } else { root }
            );
            let mut messages = Vec::new();
            while let Some(event) = conn.poll_for_event().unwrap() {
                if let Event::ClientMessage(message) = event {
                    messages.push(message);
                }
            }
            assert_eq!(messages.len(), usize::from(take));
            if take {
                assert_eq!(messages[0].window, window);
                assert_eq!(messages[0].type_, protocols);
                assert_eq!(messages[0].data.as_data32(), [take_focus, 0, 0, 0, 0]);
            }
        }
        conn.delete_property(window, xproto::AtomEnum::WM_HINTS.into())
            .unwrap()
            .check()
            .unwrap();
        conn.delete_property(window, protocols)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(
            query(&conn, window, protocols, take_focus).unwrap(),
            FocusProperties {
                wants_input: true,
                take_focus: false
            }
        );
        put_hints(&[1]); // InputHint is set but the input word is absent.
        assert!(
            !query(&conn, window, protocols, take_focus)
                .unwrap()
                .wants_input
        );
        conn.change_property8(
            xproto::PropMode::REPLACE,
            window,
            xproto::AtomEnum::WM_HINTS,
            xproto::AtomEnum::WM_HINTS,
            b"bad",
        )
        .unwrap()
        .check()
        .unwrap();
        conn.change_property32(
            xproto::PropMode::REPLACE,
            window,
            protocols,
            xproto::AtomEnum::CARDINAL,
            &[take_focus],
        )
        .unwrap()
        .check()
        .unwrap();
        assert_eq!(
            query(&conn, window, protocols, take_focus).unwrap(),
            FocusProperties {
                wants_input: true,
                take_focus: false
            }
        );
        conn.change_property8(
            xproto::PropMode::REPLACE,
            window,
            protocols,
            xproto::AtomEnum::ATOM,
            b"bad",
        )
        .unwrap()
        .check()
        .unwrap();
        assert!(
            !query(&conn, window, protocols, take_focus)
                .unwrap()
                .take_focus
        );
        put_hints(&[0, 0]); // Without InputHint, the default is still input=true.
        let mut long = vec![0; WM_PROTOCOL_ITEMS as usize + 1];
        long[0] = take_focus;
        put_protocols(&long);
        assert!(
            query(&conn, window, protocols, take_focus)
                .unwrap()
                .take_focus,
            "keep the existing bounded-prefix protocol semantics"
        );
        long[0] = 0;
        *long.last_mut().unwrap() = take_focus;
        put_protocols(&long);
        assert!(
            !query(&conn, window, protocols, take_focus)
                .unwrap()
                .take_focus
        );
        conn.destroy_window(window).unwrap().check().unwrap();
        assert_eq!(
            query(&conn, window, protocols, take_focus).unwrap(),
            FocusProperties {
                wants_input: true,
                take_focus: false
            }
        );
    }
    #[test]
    #[ignore = "private Xvfb latency comparison; run explicitly with --ignored --nocapture"]
    fn native_focus_properties_pipeline_roundtrip_benchmark() {
        let server = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = x11rb::connect(Some(server.name())).unwrap();
        let root = conn.setup().roots[screen].root;
        let atom = |name: &[u8]| conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
        let protocols = atom(b"WM_PROTOCOLS");
        let take_focus = atom(b"WM_TAKE_FOCUS");
        conn.change_property32(
            xproto::PropMode::REPLACE,
            root,
            xproto::AtomEnum::WM_HINTS,
            xproto::AtomEnum::WM_HINTS,
            &[1, 1],
        )
        .unwrap()
        .check()
        .unwrap();
        conn.change_property32(
            xproto::PropMode::REPLACE,
            root,
            protocols,
            xproto::AtomEnum::ATOM,
            &[take_focus],
        )
        .unwrap()
        .check()
        .unwrap();
        crate::backend::x11::wm::focus::compare_query_latency(
            "X11RB",
            || {
                let hints = conn
                    .get_property(
                        false,
                        root,
                        xproto::AtomEnum::WM_HINTS,
                        xproto::AtomEnum::WM_HINTS,
                        0,
                        WM_HINTS_ITEMS,
                    )
                    .unwrap()
                    .reply()
                    .unwrap();
                let protocols = conn
                    .get_property(
                        false,
                        root,
                        protocols,
                        xproto::AtomEnum::ATOM,
                        0,
                        WM_PROTOCOL_ITEMS,
                    )
                    .unwrap()
                    .reply()
                    .unwrap();
                FocusProperties::decode(
                    &hints.value32().unwrap().collect::<Vec<_>>(),
                    &protocols.value32().unwrap().collect::<Vec<_>>(),
                    take_focus,
                )
            },
            || query(&conn, root, protocols, take_focus).unwrap(),
        );
    }
}
