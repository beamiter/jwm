//! Read live drag geometry and root pointer position in one request pipeline.
use crate::backend::{api::Geometry, error::BackendError};
use x11rb::{connection::Connection, protocol::xproto::ConnectionExt};

pub(super) fn query<C: Connection>(
    conn: &C,
    window: u32,
    root: u32,
) -> Result<(Geometry, (f64, f64)), BackendError> {
    let geometry = conn.get_geometry(window)?;
    let pointer = conn.query_pointer(root)?;
    // Always consume both replies, retaining the original geometry-first error.
    let geometry = geometry.reply();
    let pointer = pointer.reply();
    let geometry = geometry?;
    let pointer = pointer?;
    Ok((
        Geometry {
            x: i32::from(geometry.x),
            y: i32::from(geometry.y),
            w: u32::from(geometry.width),
            h: u32::from(geometry.height),
            border: u32::from(geometry.border_width),
        },
        (f64::from(pointer.root_x), f64::from(pointer.root_y)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_interaction_start_snapshot_matches_sequential_reads() {
        crate::backend::x11::wm::interaction_start::native_regression(|display| {
            let (conn, _) = x11rb::connect(Some(display)).unwrap();
            move |window, root| query(&conn, window, root)
        });
    }
    #[test]
    #[ignore = "private Xvfb roundtrip comparison; run explicitly with --ignored --nocapture"]
    fn native_interaction_start_snapshot_roundtrip_benchmark() {
        crate::backend::x11::wm::interaction_start::native_benchmark("X11RB", |display| {
            let (conn, _) = x11rb::connect(Some(display)).unwrap();
            let conn = std::sync::Arc::new(conn);
            let sequential = conn.clone();
            (
                move |window, root| query(&*conn, window, root),
                move |window, root| {
                    let geometry = sequential.get_geometry(window).unwrap().reply().unwrap();
                    let pointer = sequential.query_pointer(root).unwrap().reply().unwrap();
                    (
                        Geometry {
                            x: geometry.x.into(),
                            y: geometry.y.into(),
                            w: geometry.width.into(),
                            h: geometry.height.into(),
                            border: geometry.border_width.into(),
                        },
                        (pointer.root_x.into(), pointer.root_y.into()),
                    )
                },
            )
        });
    }
}
