//! Read live drag geometry and root pointer position in one request pipeline.
use crate::backend::{api::Geometry, error::BackendError};
use xcb::x;

pub(super) fn query(
    conn: &xcb::Connection,
    window: x::Window,
    root: x::Window,
) -> Result<(Geometry, (f64, f64)), BackendError> {
    let geometry = conn.send_request(&x::GetGeometry {
        drawable: x::Drawable::Window(window),
    });
    let pointer = conn.send_request(&x::QueryPointer { window: root });
    // Do not leave a reply queued after a destroyed-window geometry failure.
    let geometry = conn.wait_for_reply(geometry);
    let pointer = conn.wait_for_reply(pointer);
    let geometry = geometry.map_err(super::backend::xcb_err)?;
    let pointer = pointer.map_err(super::backend::xcb_err)?;
    Ok((
        Geometry {
            x: i32::from(geometry.x()),
            y: i32::from(geometry.y()),
            w: u32::from(geometry.width()),
            h: u32::from(geometry.height()),
            border: u32::from(geometry.border_width()),
        },
        (f64::from(pointer.root_x()), f64::from(pointer.root_y())),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcb::XidNew;
    #[test]
    fn native_interaction_start_snapshot_matches_sequential_reads() {
        crate::backend::x11::wm::interaction_start::native_regression(|display| {
            let (conn, _) = xcb::Connection::connect(Some(display)).unwrap();
            move |window, root| query(&conn, x::Window::new(window), x::Window::new(root))
        });
    }
    #[test]
    #[ignore = "private Xvfb roundtrip comparison; run explicitly with --ignored --nocapture"]
    fn native_interaction_start_snapshot_roundtrip_benchmark() {
        crate::backend::x11::wm::interaction_start::native_benchmark("XCB", |display| {
            let (conn, _) = xcb::Connection::connect(Some(display)).unwrap();
            let conn = std::sync::Arc::new(conn);
            let sequential = conn.clone();
            (
                move |window, root| query(&conn, x::Window::new(window), x::Window::new(root)),
                move |window, root| {
                    let geometry = sequential
                        .wait_for_reply(sequential.send_request(&x::GetGeometry {
                            drawable: x::Drawable::Window(x::Window::new(window)),
                        }))
                        .unwrap();
                    let pointer = sequential
                        .wait_for_reply(sequential.send_request(&x::QueryPointer {
                            window: x::Window::new(root),
                        }))
                        .unwrap();
                    (
                        Geometry {
                            x: geometry.x().into(),
                            y: geometry.y().into(),
                            w: geometry.width().into(),
                            h: geometry.height().into(),
                            border: geometry.border_width().into(),
                        },
                        (pointer.root_x().into(), pointer.root_y().into()),
                    )
                },
            )
        });
    }
}
