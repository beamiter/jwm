/// X11 resources and bounding shapes owned by the shared compositor.
pub trait X11WindowResourceOps {
    /// Observe changes and fetch a non-default bounding shape, including
    /// the empty shape. Input-only regions never crop a client's pixels.
    fn watch_bounding_shape(&self, window: u32) -> Option<Vec<crate::core::types::Rect>>;

    fn destroy_window_resource(&self, window: u32) -> Result<(), String>;
}

/// Drive a real client from a separate connection so both compositor
/// transports observe the same sequence, including pre-existing shapes.
#[cfg(test)]
pub(crate) fn verify_client_bounding_shape(connection: &impl X11WindowResourceOps, display: &str) {
    use crate::core::types::Rect;
    use x11rb::connection::Connection;
    use x11rb::protocol::{
        shape::{ConnectionExt as _, SK, SO},
        xproto::{ClipOrdering, ConnectionExt as _, Rectangle, WindowClass},
    };
    let (client, screen) = x11rb::connect(Some(display)).unwrap();
    let window = client.generate_id().unwrap();
    client
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            client.setup().roots[screen].root,
            0,
            0,
            80,
            60,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &Default::default(),
        )
        .unwrap()
        .check()
        .unwrap();
    let set = |kind, rects: &[Rectangle]| {
        client
            .shape_rectangles(SO::SET, kind, ClipOrdering::UNSORTED, window, 0, 0, rects)
            .unwrap()
            .check()
            .unwrap();
    };
    let region = [
        Rectangle {
            x: 0,
            y: 0,
            width: 20,
            height: 60,
        },
        Rectangle {
            x: 55,
            y: 0,
            width: 25,
            height: 60,
        },
    ];
    set(SK::BOUNDING, &region);
    let expected = Some(vec![Rect::new(0, 0, 20, 60), Rect::new(55, 0, 25, 60)]);
    assert_eq!(connection.watch_bounding_shape(window), expected);
    set(SK::INPUT, &[]);
    assert_eq!(connection.watch_bounding_shape(window), expected);
    set(SK::BOUNDING, &[]);
    assert_eq!(connection.watch_bounding_shape(window), Some(vec![]));
    client
        .shape_mask(SO::SET, SK::BOUNDING, window, 0, 0, x11rb::NONE)
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(connection.watch_bounding_shape(window), None);
}
