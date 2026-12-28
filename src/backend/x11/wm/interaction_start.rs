//! Shared private-display regression and comparison for drag-start reads.
use crate::backend::{api::Geometry, error::BackendError};
use x11rb::{
    connection::Connection,
    protocol::xproto::{self, ConnectionExt},
};

type Snapshot = (Geometry, (f64, f64));
fn fields(geometry: Geometry) -> (i32, i32, u32, u32, u32) {
    (
        geometry.x,
        geometry.y,
        geometry.w,
        geometry.h,
        geometry.border,
    )
}

fn sequential(conn: &x11rb::rust_connection::RustConnection, window: u32, root: u32) -> Snapshot {
    let geometry = conn.get_geometry(window).unwrap().reply().unwrap();
    let pointer = conn.query_pointer(root).unwrap().reply().unwrap();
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
}

fn fixture(run: impl FnOnce(&str, &x11rb::rust_connection::RustConnection, u32, u32)) {
    let server = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
    let (driver, screen) = x11rb::connect(Some(server.name())).unwrap();
    let root = driver.setup().roots[screen].root;
    let window = driver.generate_id().unwrap();
    driver
        .create_window(
            0,
            window,
            root,
            10,
            20,
            100,
            120,
            2,
            xproto::WindowClass::INPUT_OUTPUT,
            0,
            &xproto::CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
    driver.map_window(window).unwrap().check().unwrap();
    run(server.name(), &driver, window, root);
}

pub(crate) fn native_regression<Q>(connect: impl FnOnce(&str) -> Q)
where
    Q: Fn(u32, u32) -> Result<Snapshot, BackendError>,
{
    fixture(|display, driver, window, root| {
        let query = connect(display);
        let cases: [(i32, i32, u32, u32, u32, i16, i16); 3] = [
            (10, 20, 100, 120, 2, 30, 40),
            (-40, -20, 256, 180, 0, 140, 160),
            (50, 60, 80, 90, 7, 6, 8),
        ];
        for (x, y, w, h, border, px, py) in cases {
            driver
                .configure_window(
                    window,
                    &xproto::ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(w)
                        .height(h)
                        .border_width(border),
                )
                .unwrap()
                .check()
                .unwrap();
            driver
                .warp_pointer(0u32, root, 0, 0, 0, 0, px, py)
                .unwrap()
                .check()
                .unwrap();
            let expected = sequential(driver, window, root);
            let observed = query(window, root).unwrap();
            assert_eq!(fields(observed.0), fields(expected.0));
            assert_eq!(observed.1, expected.1);
        }
        let invalid = driver.generate_id().unwrap();
        assert!(query(invalid, root).is_err());
        assert!(query(window, invalid).is_err());
        assert!(query(invalid, invalid).is_err());
        // A failed pair must leave the connection ready for the next drag.
        assert_eq!(
            fields(query(window, root).unwrap().0),
            fields(sequential(driver, window, root).0)
        );
        driver.destroy_window(window).unwrap().check().unwrap();
        assert!(query(window, root).is_err());
    });
}

pub(crate) fn native_benchmark<Q, S>(label: &str, connect: impl FnOnce(&str) -> (Q, S))
where
    Q: Fn(u32, u32) -> Result<Snapshot, BackendError>,
    S: Fn(u32, u32) -> Snapshot,
{
    fixture(|display, _driver, window, root| {
        let (query, sequential) = connect(display);
        let mut totals = [std::time::Duration::ZERO; 2];
        const ROUNDS: usize = 8;
        const SAMPLES: usize = 128;
        for round in 0..ROUNDS {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = std::time::Instant::now();
                for _ in 0..SAMPLES {
                    let observed = if mode == 0 {
                        sequential(window, root)
                    } else {
                        query(window, root).unwrap()
                    };
                    assert_eq!(fields(observed.0), (10, 20, 100, 120, 2));
                }
                totals[mode] += start.elapsed();
            }
        }
        eprintln!(
            "{label} drag-start pair, {} samples/path: sequential {} ns, pipelined {} ns",
            ROUNDS * SAMPLES,
            totals[0].as_nanos() / (ROUNDS * SAMPLES) as u128,
            totals[1].as_nanos() / (ROUNDS * SAMPLES) as u128
        );
    });
}
