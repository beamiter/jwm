use crate::{copy_ui, row_model, selection::PrimarySelectionExt};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::Cell,
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const PNG: &[u8] = b"\x89\x50\x4E\x47\x0D\x0A\x1A\x0A\x00\x00\x00\x0D\x49\x48\x44\x52\x00\x00\x00\x02\x00\x00\x00\x01\x08\x02\x00\x00\x00\x7B\x40\xE8\xDD\x00\x00\x00\x0D\x49\x44\x41\x54\x78\x9C\x63\xF8\xCF\x00\x04\xFF\x01\x07\x00\x01\xFF\xE2\x23\x9E\x59\x00\x00\x00\x00\x49\x45\x4E\x44\xAE\x42\x60\x82";

fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut result = vec![widget.clone()];
    let mut child = widget.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        result.extend(descendants(&widget));
    }
    result
}

fn until(mut ready: impl FnMut() -> bool, description: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "thumbnail timed out: {description}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn after_paint(window: &gtk::Window) {
    let painted = Rc::new(Cell::new(false));
    let clock = window.frame_clock().unwrap();
    let handler = clock.connect_after_paint({
        let painted = painted.clone();
        move |_| painted.set(true)
    });
    window.queue_draw();
    until(|| painted.get(), "native after-paint");
    clock.disconnect(handler);
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "jwm-grid-thumbnails-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn image_named(grid: &gtk::GridView, label: &str) -> Option<gtk::Image> {
    descendants(grid.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let image = widget.downcast::<gtk::Image>().ok()?;
            (image.widget_name() == "jwm-files-grid-icon"
                && image.is_mapped()
                && image
                    .next_sibling()
                    .and_downcast::<gtk::Label>()
                    .is_some_and(|caption| caption.text().as_str() == label))
            .then_some(image)
        })
}

fn texture(image: &gtk::Image) -> Option<gtk::gdk::Texture> {
    image.paintable().and_downcast::<gtk::gdk::Texture>()
}

#[test]
#[ignore = "requires a private X11 or native Wayland display; run in its own process"]
fn native_watched_splice_revalidates_retained_thumbnails() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("images");
    fs::create_dir(&source).unwrap();
    let name = "first.png";
    let path = source.join(name);
    let marker = source.join("z-last");
    let count = row_model::MAX_COMBINED_CHANGE as u32 + 2;
    fs::write(&path, PNG).unwrap();
    for index in 1..count {
        fs::File::create_new(source.join(format!("middle-{index}"))).unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.WatchedThumbnail")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let grid = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let grid = widget.downcast::<gtk::GridView>().ok()?;
            (grid.widget_name() == "jwm-files-grid").then_some(grid)
        })
        .unwrap();
    let selection = grid.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let rows = selection
        .model()
        .and_downcast::<row_model::FileRowModel>()
        .unwrap();
    until(|| rows.n_items() == count, "initial listing committed");
    window.activate_action("win.show-grid", None).unwrap();
    let painted = || image_named(&grid, name).and_then(|image| texture(&image));
    until(|| painted().is_some(), "initial PNG is visible");
    after_paint(&window);
    let retained = rows.item(0).unwrap();
    let original = rows.snapshot()[0].clone();
    assert_eq!(original.name, name);
    // Keep all metadata in the listing identical. Only the thumbnail
    // loader's validated version can distinguish this in-place edit.
    let rewrite = |bytes: &[u8]| {
        assert_eq!(bytes.len(), PNG.len());
        fs::write(&path, bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(original.modified.unwrap()))
            .unwrap();
    };
    rewrite(&[0; PNG.len()]);
    fs::File::create_new(&marker).unwrap();
    until(|| rows.n_items() == count + 1, "append committed");
    assert_eq!(rows.snapshot()[0], original);
    assert_eq!(rows.item(0).as_ref(), Some(&retained));
    until(
        || {
            image_named(&grid, name)
                .is_some_and(|image| texture(&image).is_none() && image.icon_name().is_some())
        },
        "retained invalid PNG clears stale pixels",
    );
    after_paint(&window);
    rewrite(PNG);
    fs::remove_file(marker).unwrap();
    until(
        || rows.n_items() == count && painted().is_some(),
        "retained row gets new validated pixels",
    );
    assert_eq!(rows.item(0), Some(retained));
    assert_eq!(rows.snapshot()[0], original);
    window.close();
}

#[test]
#[ignore = "requires a private X11 or native Wayland display; run in its own process"]
fn grid_thumbnails_follow_exact_paths_and_clear_replaced_tiles() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let first = fixture.0.join("images");
    let second = fixture.0.join("replacement");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    let raw = std::ffi::OsStr::from_bytes(b"photo %\x80.png");
    let rendered_raw = jwm_file_core::display_native_name(raw);
    fs::write(first.join(raw), PNG).unwrap();
    fs::write(
        first.join("landscape.jpg"),
        include_bytes!("../../jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg"),
    )
    .unwrap();
    let photo: Vec<u8> = (0..240 * 120)
        .flat_map(|i| {
            if i % 240 < 120 {
                [255, 0, 0]
            } else {
                [0, 0, 255]
            }
        })
        .collect();
    let pixels = glib::Bytes::from_owned(photo);
    let pixbuf = gtk::gdk_pixbuf::Pixbuf::from_bytes(
        &pixels,
        gtk::gdk_pixbuf::Colorspace::Rgb,
        false,
        8,
        240,
        120,
        720,
    );
    pixbuf
        .savev(first.join("zoom-detail.png"), "png", &[])
        .unwrap();
    fs::write(first.join("交付文件.zip"), b"archive fixture").unwrap();
    let long_name = "a-long-document-name-that-needs-two-lines-in-the-icon-grid.txt";
    fs::write(first.join(long_name), b"ordinary document").unwrap();
    fs::write(second.join(raw), b"this name now contains text").unwrap();
    std::os::unix::fs::symlink(first.join(raw), first.join("linked.png")).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ThumbnailAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &first,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let grid = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::GridView>().ok())
        .unwrap();
    let selection = grid.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let rows = selection
        .model()
        .and_downcast::<row_model::FileRowModel>()
        .unwrap();
    let action = |name: &str| {
        gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    };
    let current_path = |path: &Path| {
        window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
    };
    until(
        || current_path(&first) && rows.n_items() == 6,
        "initial listing",
    );
    assert!(
        descendants(grid.upcast_ref())
            .into_iter()
            .all(|widget| { !widget.is_mapped() || widget.widget_name() != "jwm-files-grid-icon" })
    );
    action("win.show-grid");
    until(|| grid.is_mapped(), "icon grid mapped");
    let raw_position = (0..rows.n_items())
        .find(|&position| rows.native_name_at(position).as_deref() == Some(raw))
        .unwrap();
    selection.set_selected(raw_position);
    action("win.location");
    let address = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    let focus = gtk::prelude::GtkWindowExt::focus(&window).unwrap();
    assert!(focus == address || focus.is_ancestor(&address));
    until(
        || {
            image_named(&grid, &rendered_raw)
                .and_then(|image| texture(&image))
                .is_some()
                && image_named(&grid, "landscape.jpg")
                    .and_then(|image| texture(&image))
                    .is_some()
        },
        "PNG and JPEG thumbnails decoded",
    );
    after_paint(&window);
    assert_eq!(
        gtk::prelude::GtkWindowExt::focus(&window),
        Some(focus.clone())
    );
    assert_eq!(selection.selected(), raw_position);
    let raw_image = image_named(&grid, &rendered_raw).unwrap();
    let png_texture = texture(&raw_image).unwrap();
    assert_eq!((png_texture.width(), png_texture.height()), (2, 1));
    let mut pixels = [0_u8; 8];
    png_texture.download(&mut pixels, 8);
    assert_eq!(
        u32::from_ne_bytes(pixels[..4].try_into().unwrap()),
        0xffff0000
    );
    assert_eq!(
        u32::from_ne_bytes(pixels[4..].try_into().unwrap()),
        0xff0000ff
    );
    assert!(raw_image.icon_name().is_none());
    let jpeg = texture(&image_named(&grid, "landscape.jpg").unwrap()).unwrap();
    assert!(jpeg.width() <= 256 && jpeg.height() <= 256);
    let zoom_dimensions = |width, height| {
        image_named(&grid, "zoom-detail.png")
            .and_then(|image| texture(&image))
            .is_some_and(|image| image.width() == width && image.height() == height)
    };
    until(|| zoom_dimensions(56, 28), "normal photo resolution");
    action("win.zoom-in");
    until(
        || zoom_dimensions(84, 42),
        "150% redecodes an 84-pixel photo",
    );
    action("win.zoom-in");
    until(
        || zoom_dimensions(120, 60),
        "200% redecodes a 120-pixel photo",
    );
    after_paint(&window);
    let detailed = texture(&image_named(&grid, "zoom-detail.png").unwrap()).unwrap();
    let mut rgba = vec![0_u8; 120 * 60 * 4];
    detailed.download(&mut rgba, 120 * 4);
    let at = |x: usize, y: usize| {
        let offset = (y * 120 + x) * 4;
        u32::from_ne_bytes(rgba[offset..offset + 4].try_into().unwrap())
    };
    assert_eq!(at(8, 30), 0xffff0000);
    assert_eq!(at(110, 30), 0xff0000ff);
    action("win.zoom-reset");
    action("win.zoom-in");
    action("win.zoom-reset");
    until(
        || zoom_dimensions(56, 28),
        "rapid zoom leaves the last requested resolution",
    );
    assert_eq!(selection.selected(), raw_position);
    println!("Native Files photo zoom: 56/84/120 pixels, exact color and final zoom verified");

    for (name, lines) in [("交付文件.zip", 1), (long_name, 2), ("linked.png", 1)] {
        let image = image_named(&grid, name).unwrap();
        assert!(texture(&image).is_none(), "{name} has a generic icon");
        assert!(image.icon_name().is_some());
        let label = image.next_sibling().and_downcast::<gtk::Label>().unwrap();
        assert_eq!(label.layout().line_count(), lines, "grid filename {name}");
    }
    action("win.grid-thumbnails");
    until(
        || {
            image_named(&grid, &rendered_raw).is_some_and(|image| {
                texture(&image).is_none()
                    && image.icon_name().as_deref() == Some("image-x-generic-symbolic")
            })
        },
        "turning off thumbnails restores the file type icon",
    );
    after_paint(&window);
    assert_eq!(selection.selected(), raw_position);
    assert_eq!(
        gtk::prelude::GtkWindowExt::focus(&window),
        Some(focus.clone())
    );
    action("win.grid-thumbnails");
    until(
        || {
            image_named(&grid, &rendered_raw)
                .and_then(|image| texture(&image))
                .is_some()
        },
        "turning thumbnails back on validates the original source",
    );
    after_paint(&window);

    address.set_text(second.to_str().unwrap());
    address.emit_activate();
    until(
        || current_path(&second) && rows.n_items() == 1,
        "same-name replacement listing",
    );
    until(
        || {
            image_named(&grid, &rendered_raw)
                .is_some_and(|image| texture(&image).is_none() && image.icon_name().is_some())
        },
        "invalid image has no retained old texture",
    );
    after_paint(&window);
    assert!(texture(&image_named(&grid, &rendered_raw).unwrap()).is_none());
    fs::write(second.join(raw), PNG).unwrap();
    until(
        || {
            image_named(&grid, &rendered_raw)
                .and_then(|image| texture(&image))
                .is_some()
        },
        "watch refresh loads newly valid image",
    );
    after_paint(&window);

    // Keep the inode while changing its version to exercise cache validation.
    let before = fs::metadata(second.join(raw)).unwrap();
    fs::write(second.join(raw), b"invalidated in place").unwrap();
    let after = fs::metadata(second.join(raw)).unwrap();
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
    until(
        || {
            image_named(&grid, &rendered_raw)
                .is_some_and(|image| texture(&image).is_none() && image.icon_name().is_some())
        },
        "same-inode version change clears decoded pixels",
    );
    after_paint(&window);
    assert!(texture(&image_named(&grid, &rendered_raw).unwrap()).is_none());
    assert_eq!(fs::read(first.join(raw)).unwrap(), PNG);
    assert_eq!(fs::read(second.join(raw)).unwrap(), b"invalidated in place");
    window.close();
    println!(
        "GTK4 grid thumbnails: exact PNG pixels, JPEG, focused selection, toggle and stale tile replacement verified"
    );
}

#[test]
#[ignore = "requires a private X11 or native Wayland display; run in its own process"]
fn grid_thumbnails_revisit_visible_rows_without_reusing_offscreen_pixels() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("mixed");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("000-visible.png"), PNG).unwrap();
    fs::write(source.join("001-invalid.png"), b"not an image").unwrap();
    // Valid image bytes with an unsupported extension must keep their ordinary icon.
    fs::write(source.join("002-unsupported.txt"), PNG).unwrap();
    for index in 0..320 {
        fs::write(source.join(format!("middle-{index:03}.txt")), b"document").unwrap();
    }
    fs::write(source.join("zzz-visible.png"), PNG).unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ThumbnailViewportAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let grid = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let grid = widget.downcast::<gtk::GridView>().ok()?;
            (grid.widget_name() == "jwm-files-grid").then_some(grid)
        })
        .unwrap();
    let selection = grid.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let rows = selection
        .model()
        .and_downcast::<row_model::FileRowModel>()
        .unwrap();
    until(|| rows.n_items() == 324, "mixed listing committed");
    window.activate_action("win.show-grid", None).unwrap();
    let visible_image = |name: &str| {
        image_named(&grid, name).filter(|image| {
            image.compute_bounds(&grid).is_some_and(|bounds| {
                bounds.y() >= 0.0 && bounds.y() + bounds.height() <= grid.height() as f32
            })
        })
    };
    until(
        || {
            visible_image("000-visible.png")
                .and_then(|image| texture(&image))
                .is_some()
        },
        "first viewport image decoded",
    );
    for name in ["001-invalid.png", "002-unsupported.txt"] {
        let image = visible_image(name).unwrap();
        assert!(texture(&image).is_none(), "{name} retains the generic icon");
        assert!(image.icon_name().is_some());
    }
    let scroll = grid.vadjustment().unwrap();
    until(
        || scroll.upper() > scroll.page_size() * 2.0,
        "grid has multiple viewports",
    );
    for _ in 0..2 {
        scroll.set_value((scroll.upper() - scroll.page_size()).max(0.0));
        until(
            || {
                visible_image("zzz-visible.png")
                    .and_then(|image| texture(&image))
                    .is_some()
            },
            "last viewport image decoded",
        );
        after_paint(&window);
        scroll.set_value(0.0);
        until(
            || {
                visible_image("000-visible.png")
                    .and_then(|image| texture(&image))
                    .is_some()
            },
            "revisited first viewport image restored",
        );
        after_paint(&window);
    }
    scroll.set_value((scroll.upper() - scroll.page_size()).max(0.0));
    until(
        || {
            visible_image("zzz-visible.png")
                .and_then(|image| texture(&image))
                .is_some()
        },
        "old first row is offscreen",
    );
    let old = fs::metadata(source.join("000-visible.png")).unwrap();
    fs::write(
        source.join("000-visible.png"),
        b"invalidated while offscreen",
    )
    .unwrap();
    let changed = fs::metadata(source.join("000-visible.png")).unwrap();
    assert_eq!((old.dev(), old.ino()), (changed.dev(), changed.ino()));
    // Return through the production visibility scheduler; stale cached pixels must
    // never become the final rendered state of this same-inode, changed version.
    scroll.set_value(0.0);
    until(
        || {
            visible_image("000-visible.png")
                .is_some_and(|image| texture(&image).is_none() && image.icon_name().is_some())
        },
        "offscreen invalidation stays generic on revisit",
    );
    after_paint(&window);
    assert!(texture(&visible_image("000-visible.png").unwrap()).is_none());
    fs::write(source.join("000-visible.png"), PNG).unwrap();
    until(
        || {
            visible_image("000-visible.png")
                .and_then(|image| texture(&image))
                .is_some()
        },
        "revisited valid replacement decodes",
    );
    let decoded = texture(&visible_image("000-visible.png").unwrap()).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (2, 1));
    let mut pixels = [0_u8; 8];
    decoded.download(&mut pixels, 8);
    assert_eq!(
        u32::from_ne_bytes(pixels[..4].try_into().unwrap()),
        0xffff0000
    );
    assert_eq!(
        u32::from_ne_bytes(pixels[4..].try_into().unwrap()),
        0xff0000ff
    );
    for name in ["001-invalid.png", "002-unsupported.txt"] {
        assert!(
            texture(&visible_image(name).unwrap()).is_none(),
            "{name} never inherits a recycled image texture"
        );
    }
    window.close();
}
