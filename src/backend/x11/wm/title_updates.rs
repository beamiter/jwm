//! Keep the first title refresh immediate and the final refresh in each
//! bounded burst. Every intervening raw event is a boundary, even if ignored.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TitleKey {
    window: u32,
    atom: u32,
}

pub(crate) fn title_key(
    window: u32,
    atom: u32,
    new_value: bool,
    synthetic: bool,
    modern_title: u32,
    legacy_title: u32,
) -> Option<TitleKey> {
    (new_value && !synthetic && (atom == modern_title || atom == legacy_title))
        .then_some(TitleKey { window, atom })
}

pub(crate) struct TitleUpdates<T> {
    key: Option<TitleKey>,
    pending: Option<T>,
}

impl<T> Default for TitleUpdates<T> {
    fn default() -> Self {
        Self {
            key: None,
            pending: None,
        }
    }
}

impl<T> TitleUpdates<T> {
    /// The first event stays immediate. A repeated key replaces only the tail.
    /// A missing key/event flushes that tail before any following event.
    pub(crate) fn push(&mut self, event: Option<T>, key: Option<TitleKey>) -> [Option<T>; 2] {
        let key = key.filter(|_| event.is_some());
        if key.is_some() && key == self.key {
            self.pending = event;
            return [None, None];
        }
        let previous = self.finish();
        self.key = key;
        [previous, event]
    }

    /// Empty polls and budget exhaustion finish the burst without a timer.
    pub(crate) fn finish(&mut self) -> Option<T> {
        self.key = None;
        self.pending.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(window: u32, atom: u32) -> Option<TitleKey> {
        title_key(window, atom, true, false, 10, 11)
    }

    #[test]
    fn first_refresh_is_immediate_and_only_the_latest_tail_is_retained() {
        let mut updates = TitleUpdates::default();
        assert_eq!(updates.push(Some(0), key(1, 10)), [None, Some(0)]);
        for value in 1..20 {
            assert_eq!(updates.push(Some(value), key(1, 10)), [None, None]);
        }
        assert_eq!(updates.finish(), Some(19));
        assert_eq!(updates.finish(), None);
        assert_eq!(updates.push(Some(20), key(1, 10)), [None, Some(20)]);
    }

    #[test]
    fn ignored_events_and_different_keys_flush_in_order() {
        let mut updates = TitleUpdates::default();
        updates.push(Some(0), key(1, 10));
        updates.push(Some(1), key(1, 10));
        assert_eq!(updates.push(None, None), [Some(1), None]);
        assert_eq!(updates.push(Some(2), key(1, 10)), [None, Some(2)]);
        updates.push(Some(3), key(1, 10));
        assert_eq!(updates.push(Some(4), key(2, 10)), [Some(3), Some(4)]);
        updates.push(Some(5), key(2, 10));
        assert_eq!(updates.push(Some(6), key(2, 11)), [Some(5), Some(6)]);
        updates.push(Some(7), key(2, 11));
        assert_eq!(updates.push(Some(8), None), [Some(7), Some(8)]);
    }

    #[test]
    fn deletion_synthetic_and_unrelated_properties_are_boundaries() {
        assert!(title_key(1, 10, false, false, 10, 11).is_none());
        assert!(title_key(1, 10, true, true, 10, 11).is_none());
        assert!(key(1, 12).is_none());
    }
}

#[cfg(test)]
pub(crate) fn native_boundaries(
    display: &str,
    root: u32,
    windows: [u32; 2],
    modern: u32,
    utf8: u32,
    mut dispatch: impl FnMut() -> Vec<Option<u32>>,
) {
    use x11rb::{
        connection::Connection,
        protocol::xproto::{self, ConnectionExt},
        wrapper::ConnectionExt as _,
    };
    let (driver, _) = x11rb::connect(Some(display)).unwrap();
    let write = |window, atom, count| {
        for index in 0..count {
            driver
                .change_property8(
                    xproto::PropMode::REPLACE,
                    window,
                    atom,
                    utf8,
                    format!("boundary-{index}").as_bytes(),
                )
                .unwrap();
        }
    };
    fn phase(
        driver: &x11rb::rust_connection::RustConnection,
        dispatch: &mut impl FnMut() -> Vec<Option<u32>>,
        expected: &[Option<u32>],
        label: &str,
    ) {
        driver.get_input_focus().unwrap().reply().unwrap();
        assert_eq!(dispatch(), expected, "{label}");
    }
    let window = windows[0];
    let other = driver
        .intern_atom(false, b"JWM_TITLE_OTHER_PROPERTY")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    write(window, modern, 3);
    write(window, other, 1);
    write(window, modern, 3);
    phase(
        &driver,
        &mut dispatch,
        &[Some(window), Some(window), None, Some(window), Some(window)],
        "unrelated property splits two title bursts",
    );
    write(window, modern, 3);
    let ignored = driver.generate_id().unwrap();
    driver
        .create_window(
            0,
            ignored,
            root,
            0,
            0,
            4,
            4,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            0,
            &xproto::CreateWindowAux::new(),
        )
        .unwrap();
    write(window, modern, 3);
    phase(
        &driver,
        &mut dispatch,
        &[Some(window); 4],
        "ignored native CreateNotify is still a boundary",
    );
    write(window, modern, 3);
    driver.delete_property(window, modern).unwrap();
    write(window, modern, 3);
    phase(
        &driver,
        &mut dispatch,
        &[Some(window); 5],
        "Delete retains its position between title bursts",
    );
    write(window, modern, 3);
    driver
        .send_event(
            false,
            window,
            xproto::EventMask::PROPERTY_CHANGE,
            xproto::PropertyNotifyEvent {
                response_type: xproto::PROPERTY_NOTIFY_EVENT,
                sequence: 0,
                window,
                atom: modern,
                time: 0,
                state: xproto::Property::NEW_VALUE,
            },
        )
        .unwrap();
    write(window, modern, 3);
    phase(
        &driver,
        &mut dispatch,
        &[Some(window); 5],
        "synthetic NewValue retains its position",
    );
    write(window, modern, 3);
    write(window, xproto::AtomEnum::WM_NAME.into(), 3);
    write(window, modern, 3);
    phase(
        &driver,
        &mut dispatch,
        &[Some(window); 6],
        "legacy and modern title atoms do not merge",
    );
    write(window, modern, 3);
    write(windows[1], modern, 3);
    write(window, modern, 3);
    phase(
        &driver,
        &mut dispatch,
        &[
            Some(window),
            Some(window),
            Some(windows[1]),
            Some(windows[1]),
            Some(window),
            Some(window),
        ],
        "distinct windows do not merge",
    );
    for _ in 0..2 {
        write(window, modern, 3);
        phase(
            &driver,
            &mut dispatch,
            &[Some(window); 2],
            "an idle boundary starts a fresh title burst",
        );
    }
    write(window, modern, 130);
    driver.get_input_focus().unwrap().reply().unwrap();
    assert_eq!(
        dispatch(),
        [Some(window); 2],
        "first fair batch flushes its final title"
    );
    let mut delivered = 0;
    for _ in 0..4 {
        let refreshed = dispatch();
        let count = refreshed.len();
        assert!(refreshed.iter().all(|id| *id == Some(window)));
        assert!(count <= 2, "one title burst per bounded continuation");
        delivered += count;
        if count == 0 {
            break;
        }
    }
    assert!(
        delivered >= 2,
        "raw budget leaves later title updates for another dispatch"
    );
}
