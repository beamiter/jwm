//! Native-size snapshots for NVIDIA X11 desktop capture. Copy only the granted
//! rectangle before reading pixels back from a drawable the compositor cannot change.
use super::*;
use x11rb::protocol::xproto::Rectangle;

pub(super) struct DesktopReadback {
    pub(super) shm: ShmReadback,
    snapshot: Option<Snapshot>,
}

impl DesktopReadback {
    pub(super) fn new(shm: ShmReadback, snapshot: bool) -> Self {
        Self {
            shm,
            snapshot: snapshot.then(Snapshot::default),
        }
    }

    pub(super) fn uses_snapshot(&self) -> bool {
        self.snapshot.is_some()
    }

    pub(super) fn capture(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        drawable: Window,
        origin: (i16, i16),
        size: (u16, u16),
        allow_snapshot: bool,
        buffers: &mut CaptureImageRecycler,
        mut metrics: Option<&mut X11CaptureMetrics>,
    ) -> RemoteResult<RgbImage> {
        let screen = &conn.setup().roots[screen_num];
        let layout = ReadbackLayout::ReplyVisual {
            screen_num,
            expected_depth: screen.root_depth,
        };
        let Some(snapshot) = &mut self.snapshot else {
            return self
                .shm
                .capture_rgb(conn, drawable, origin, size, layout, buffers, metrics);
        };
        if !allow_snapshot {
            return core_capture_rgb(conn, drawable, origin, size, layout, buffers, metrics);
        }

        let result = (|| -> RemoteResult<_> {
            let target = snapshot.target(conn, screen, size)?;
            // A resize can clip a successful CopyArea. Clear the destination so
            // a clipped edge can never contain pixels from a previous source.
            let rect = Rectangle {
                x: 0,
                y: 0,
                width: size.0,
                height: size.1,
            };
            let clear = conn.poly_fill_rectangle(target.pixmap, target.gc, &[rect])?;
            let copy = conn.copy_area(
                drawable,
                target.pixmap,
                target.gc,
                origin.0,
                origin.1,
                0,
                0,
                size.0,
                size.1,
            )?;
            let pixels = self.shm.capture_rgb(
                conn,
                target.pixmap,
                (0, 0),
                size,
                target.layout,
                buffers,
                metrics.as_deref_mut(),
            );
            // The readback reply orders both preceding requests. A readable
            // pixmap is not evidence that the copy into it succeeded.
            clear.check()?;
            copy.check()?;
            pixels
        })();
        match result {
            Ok(image) => Ok(image),
            Err(error) => {
                // A lost drawable must still reach the normal source recovery
                // path. Retire staging only if this same source is readable.
                let image =
                    core_capture_rgb(conn, drawable, origin, size, layout, buffers, metrics)?;
                eprintln!("jwm-remote: X11 snapshot unavailable ({error}); using core GetImage");
                self.release(conn);
                Ok(image)
            }
        }
    }

    pub(super) fn release(&mut self, conn: &RustConnection) {
        if let Some(mut snapshot) = self.snapshot.take() {
            snapshot.release(conn);
        }
        self.shm.release(conn);
    }
}

struct CopyTarget {
    pixmap: Pixmap,
    gc: Gcontext,
    size: (u16, u16),
    layout: ReadbackLayout,
}

#[derive(Default)]
struct Snapshot {
    target: Option<CopyTarget>,
}

impl Snapshot {
    fn target(
        &mut self,
        conn: &RustConnection,
        screen: &Screen,
        size: (u16, u16),
    ) -> RemoteResult<&CopyTarget> {
        if !self
            .target
            .as_ref()
            .is_some_and(|t| size.0 <= t.size.0 && size.1 <= t.size.1)
        {
            let format = conn
                .setup()
                .pixmap_formats
                .iter()
                .find(|f| f.depth == screen.root_depth)
                .ok_or_else(|| invalid_data("X11 root pixmap format unavailable"))?;
            root_staging_bytes(size.0, size.1, *format)
                .ok_or_else(|| invalid_data("X11 snapshot exceeds the staging budget"))?;
            // The Composite overlay has the root visual. A pixmap readback
            // reports visual NONE, so retain the source's actual channel masks.
            let visual = find_visual(screen, screen.root_visual)
                .filter(|v| v.class == VisualClass::TRUE_COLOR)
                .ok_or_else(|| invalid_data("remote capture requires a TrueColor root visual"))?;
            let layout = ReadbackLayout::Known {
                expected_depth: screen.root_depth,
                layout: PixelLayout::from_visual_type(visual)?,
                standard_bgrx_visual: is_standard_bgrx_visual(visual),
            };
            self.release(conn);
            let (pixmap, gc) = create_copy_pixmap(conn, screen.root, screen.root_depth, size)?;
            self.target = Some(CopyTarget {
                pixmap,
                gc,
                size,
                layout,
            });
        }
        Ok(self.target.as_ref().expect("snapshot target initialized"))
    }

    fn release(&mut self, conn: &RustConnection) {
        if let Some(target) = self.target.take() {
            free_gc_and_pixmap_checked(conn, target.gc, target.pixmap);
        }
    }
}

pub(super) fn create_copy_pixmap(
    conn: &RustConnection,
    root: Window,
    depth: u8,
    size: (u16, u16),
) -> RemoteResult<(Pixmap, Gcontext)> {
    let pixmap = conn.generate_id()?;
    let gc = conn.generate_id()?;
    conn.create_pixmap(depth, pixmap, root, size.0, size.1)?
        .check()?;
    let create_gc = || -> RemoteResult<()> {
        conn.create_gc(
            gc,
            pixmap,
            &CreateGCAux::new()
                .subwindow_mode(SubwindowMode::INCLUDE_INFERIORS)
                .graphics_exposures(0_u32),
        )?
        .check()?;
        Ok(())
    };
    if let Err(error) = create_gc() {
        free_pixmap_checked(conn, pixmap);
        return Err(error);
    }
    Ok((pixmap, gc))
}

#[cfg(all(
    test,
    any(
        feature = "backend-x11rb",
        feature = "backend-xcb",
        feature = "wayland-backends"
    )
))]
#[test]
fn failed_snapshot_copy_never_publishes_the_previous_source() {
    let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
    let (conn, screen_num) = open_display(Some(x11.name())).unwrap();
    let screen = &conn.setup().roots[screen_num];
    let mut readback = DesktopReadback::new(ShmReadback::Disabled, true);
    let mut buffers = CaptureImageRecycler::default();
    let mut capture = |readback: &mut DesktopReadback, source| {
        readback.capture(
            &conn,
            screen_num,
            source,
            (9, 7),
            (11, 5),
            true,
            &mut buffers,
            None,
        )
    };
    capture(&mut readback, screen.root).unwrap();
    let missing_drawable = conn.generate_id().unwrap();
    assert!(capture(&mut readback, missing_drawable).is_err());
    assert!(readback.uses_snapshot());

    // The destination still reads successfully even when the copy GC is lost.
    let gc = readback
        .snapshot
        .as_ref()
        .unwrap()
        .target
        .as_ref()
        .unwrap()
        .gc;
    conn.free_gc(gc).unwrap().check().unwrap();
    let paint = conn.generate_id().unwrap();
    conn.create_gc(
        paint,
        screen.root,
        &CreateGCAux::new().foreground(0x123456_u32),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.poly_fill_rectangle(
        screen.root,
        paint,
        &[Rectangle {
            x: 9,
            y: 7,
            width: 11,
            height: 5,
        }],
    )
    .unwrap()
    .check()
    .unwrap();
    let image = capture(&mut readback, screen.root).unwrap();
    assert!(image.pixels().all(|p| p.0 == [0x12, 0x34, 0x56]));
    assert!(!readback.uses_snapshot());
}
