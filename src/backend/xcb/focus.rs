//! Fetch both ICCCM focus properties before either reply is awaited.
use crate::backend::error::BackendError;
use crate::backend::x11::wm::{
    focus::{FocusProperties, WM_HINTS_ITEMS, WM_PROTOCOL_ITEMS},
    wm_take_focus_message,
};
use xcb::{Xid, x};

pub(super) fn query(
    conn: &xcb::Connection,
    window: x::Window,
    hints: x::Atom,
    protocols: x::Atom,
    take_focus: x::Atom,
) -> Result<FocusProperties, BackendError> {
    let hints = conn.send_request(&x::GetProperty {
        delete: false,
        window,
        property: hints,
        r#type: hints,
        long_offset: 0,
        long_length: WM_HINTS_ITEMS,
    });
    let protocols = conn.send_request(&x::GetProperty {
        delete: false,
        window,
        property: protocols,
        r#type: x::ATOM_ATOM,
        long_offset: 0,
        long_length: WM_PROTOCOL_ITEMS,
    });
    conn.flush().map_err(super::backend::xcb_err)?;
    let hints = conn.wait_for_reply(hints).ok();
    let protocols = conn.wait_for_reply(protocols).ok();
    fn words(reply: &x::GetPropertyReply) -> &[u32] {
        if reply.format() == 32 {
            reply.value::<u32>()
        } else {
            &[]
        }
    }
    Ok(FocusProperties::decode(
        hints.as_ref().map(words).unwrap_or_default(),
        protocols.as_ref().map(words).unwrap_or_default(),
        take_focus.resource_id(),
    ))
}

pub(super) fn send(
    conn: &xcb::Connection,
    window: x::Window,
    protocols: x::Atom,
    take_focus: x::Atom,
) -> Result<(), BackendError> {
    let event = x::ClientMessageEvent::new(
        window,
        protocols,
        x::ClientMessageData::Data32(wm_take_focus_message(
            take_focus.resource_id(),
            x::CURRENT_TIME,
        )),
    );
    conn.send_and_check_request(&x::SendEvent {
        propagate: false,
        destination: x::SendEventDest::Window(window),
        event_mask: x::EventMask::NO_EVENT,
        event: &event,
    })
    .map_err(super::backend::xcb_err)?;
    conn.flush().map_err(super::backend::xcb_err)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_focus_properties_pipeline_preserves_icccm_models() {
        let server = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = xcb::Connection::connect(Some(server.name())).unwrap();
        let root = conn
            .get_setup()
            .roots()
            .nth(screen as usize)
            .unwrap()
            .root();
        let atom = |name: &[u8]| {
            conn.wait_for_reply(conn.send_request(&x::InternAtom {
                only_if_exists: false,
                name,
            }))
            .unwrap()
            .atom()
        };
        let hints = x::ATOM_WM_HINTS;
        let protocols = atom(b"WM_PROTOCOLS");
        let take_focus = atom(b"WM_TAKE_FOCUS");
        let take_focus_id = take_focus.resource_id();
        let window: x::Window = conn.generate_id();
        conn.send_and_check_request(&x::CreateWindow {
            depth: 0,
            wid: window,
            parent: root,
            x: 2,
            y: 3,
            width: 40,
            height: 50,
            border_width: 0,
            class: x::WindowClass::InputOutput,
            visual: 0,
            value_list: &[],
        })
        .unwrap();
        conn.send_and_check_request(&x::MapWindow { window })
            .unwrap();
        let put = |property, r#type, data: &[u32]| {
            conn.send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window,
                property,
                r#type,
                data,
            })
            .unwrap()
        };
        for (input, take) in [(true, false), (true, true), (false, true), (false, false)] {
            put(hints, hints, &[1, u32::from(input)]);
            put(
                protocols,
                x::ATOM_ATOM,
                if take {
                    std::slice::from_ref(&take_focus_id)
                } else {
                    &[]
                },
            );
            let properties = query(&conn, window, hints, protocols, take_focus).unwrap();
            assert_eq!(
                properties,
                FocusProperties {
                    wants_input: input,
                    take_focus: take
                }
            );
            conn.send_and_check_request(&x::SetInputFocus {
                revert_to: x::InputFocus::PointerRoot,
                focus: root,
                time: x::CURRENT_TIME,
            })
            .unwrap();
            if properties.wants_input {
                conn.send_and_check_request(&x::SetInputFocus {
                    revert_to: x::InputFocus::Parent,
                    focus: window,
                    time: x::CURRENT_TIME,
                })
                .unwrap();
            }
            if properties.take_focus {
                send(&conn, window, protocols, take_focus).unwrap();
            }
            let focused = conn
                .wait_for_reply(conn.send_request(&x::GetInputFocus {}))
                .unwrap()
                .focus();
            assert_eq!(focused, if input { window } else { root });
            let mut messages = Vec::new();
            while let Some(event) = conn.poll_for_event().unwrap() {
                if let xcb::Event::X(x::Event::ClientMessage(message)) = event {
                    messages.push(message);
                }
            }
            assert_eq!(messages.len(), usize::from(take));
            if take {
                assert_eq!(messages[0].window(), window);
                assert_eq!(messages[0].r#type(), protocols);
                assert!(
                    matches!(messages[0].data(), x::ClientMessageData::Data32(values)
                    if values == [take_focus.resource_id(), 0, 0, 0, 0])
                );
            }
        }
        for property in [hints, protocols] {
            conn.send_and_check_request(&x::DeleteProperty { window, property })
                .unwrap();
        }
        assert_eq!(
            query(&conn, window, hints, protocols, take_focus).unwrap(),
            FocusProperties {
                wants_input: true,
                take_focus: false
            }
        );
        put(hints, hints, &[1]);
        assert!(
            !query(&conn, window, hints, protocols, take_focus)
                .unwrap()
                .wants_input
        );
        conn.send_and_check_request(&x::ChangeProperty {
            mode: x::PropMode::Replace,
            window,
            property: hints,
            r#type: hints,
            data: b"bad",
        })
        .unwrap();
        put(protocols, x::ATOM_CARDINAL, &[take_focus.resource_id()]);
        assert_eq!(
            query(&conn, window, hints, protocols, take_focus).unwrap(),
            FocusProperties {
                wants_input: true,
                take_focus: false
            }
        );
        conn.send_and_check_request(&x::ChangeProperty {
            mode: x::PropMode::Replace,
            window,
            property: protocols,
            r#type: x::ATOM_ATOM,
            data: b"bad",
        })
        .unwrap();
        assert!(
            !query(&conn, window, hints, protocols, take_focus)
                .unwrap()
                .take_focus
        );
        put(hints, hints, &[0, 0]);
        let mut long = vec![0; WM_PROTOCOL_ITEMS as usize + 1];
        long[0] = take_focus.resource_id();
        put(protocols, x::ATOM_ATOM, &long);
        assert!(
            query(&conn, window, hints, protocols, take_focus)
                .unwrap()
                .take_focus,
            "keep bounded-prefix protocol membership"
        );
        long[0] = 0;
        *long.last_mut().unwrap() = take_focus.resource_id();
        put(protocols, x::ATOM_ATOM, &long);
        assert!(
            !query(&conn, window, hints, protocols, take_focus)
                .unwrap()
                .take_focus
        );
        conn.send_and_check_request(&x::DestroyWindow { window })
            .unwrap();
        assert_eq!(
            query(&conn, window, hints, protocols, take_focus).unwrap(),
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
        let (conn, screen) = xcb::Connection::connect(Some(server.name())).unwrap();
        let root = conn
            .get_setup()
            .roots()
            .nth(screen as usize)
            .unwrap()
            .root();
        let atom = |name: &[u8]| {
            conn.wait_for_reply(conn.send_request(&x::InternAtom {
                only_if_exists: false,
                name,
            }))
            .unwrap()
            .atom()
        };
        let hints = x::ATOM_WM_HINTS;
        let protocols = atom(b"WM_PROTOCOLS");
        let take_focus = atom(b"WM_TAKE_FOCUS");
        for (property, r#type, data) in [
            (hints, hints, vec![1, 1]),
            (protocols, x::ATOM_ATOM, vec![take_focus.resource_id()]),
        ] {
            conn.send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: root,
                property,
                r#type,
                data: &data,
            })
            .unwrap();
        }
        crate::backend::x11::wm::focus::compare_query_latency(
            "XCB",
            || {
                let hints = conn
                    .wait_for_reply(conn.send_request(&x::GetProperty {
                        delete: false,
                        window: root,
                        property: hints,
                        r#type: hints,
                        long_offset: 0,
                        long_length: WM_HINTS_ITEMS,
                    }))
                    .unwrap();
                let protocols = conn
                    .wait_for_reply(conn.send_request(&x::GetProperty {
                        delete: false,
                        window: root,
                        property: protocols,
                        r#type: x::ATOM_ATOM,
                        long_offset: 0,
                        long_length: WM_PROTOCOL_ITEMS,
                    }))
                    .unwrap();
                FocusProperties::decode(
                    hints.value::<u32>(),
                    protocols.value::<u32>(),
                    take_focus.resource_id(),
                )
            },
            || query(&conn, root, hints, protocols, take_focus).unwrap(),
        );
    }
}
