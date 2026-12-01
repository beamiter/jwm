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
                && image.parent()?.tooltip_text().as_deref() == Some(label))
            .then_some(image)
        })
}

fn texture(image: &gtk::Image) -> Option<gtk::gdk::Texture> {
    image.paintable().and_downcast::<gtk::gdk::Texture>()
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
        || current_path(&first) && rows.n_items() == 5,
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
