//! Opt-in companion to tests/preview-stage-pilot.py. Measure an in-memory
//! JPEG and hand already decoded frames to GTK on demand.
use gtk::prelude::*;
use gtk4::{self as gtk, gdk, glib};
use jwm_file_core::{Cancellation, PreviewFormat, PreviewSize, decode_preview_image};
use std::{env, fs, time::Instant};

struct Frame {
    width: i32,
    height: i32,
    rgba: glib::Bytes,
}

impl Frame {
    fn bind(&self, picture: &gtk::Picture) {
        let texture = gdk::MemoryTexture::new(
            self.width,
            self.height,
            gdk::MemoryFormat::R8g8b8a8,
            &self.rgba,
            self.width as usize * 4,
        );
        picture.set_paintable(Some(&texture));
    }
}

fn main() {
    let mut args = env::args_os().skip(1);
    let jpeg = fs::read(args.next().expect("pass the verified JPEG path")).unwrap();
    let trials: usize = args.next().unwrap().to_str().unwrap().parse().unwrap();
    let mode = args.next();
    let decode_only = mode.as_deref() == Some(std::ffi::OsStr::new("--decode-only"));
    assert!((1..=10).contains(&trials) && (mode.is_none() || decode_only) && args.next().is_none());
    let fit_size = PreviewSize::Fit {
        width: 640,
        height: 480,
    };
    let mut fit = None;
    let mut original = None;
    for trial in 0..trials {
        let mut order = [(fit_size, "fit"), (PreviewSize::Original, "original")];
        if trial % 2 == 1 {
            order.reverse();
        }
        for (size, name) in order {
            let start = Instant::now();
            let decoded =
                decode_preview_image(&jpeg, PreviewFormat::Jpeg, size, &Cancellation::default())
                    .unwrap();
            let ms = start.elapsed().as_secs_f64() * 1e3;
            assert_eq!((decoded.source_width, decoded.source_height), (3200, 2400));
            let image = decoded.image;
            assert_eq!(
                (image.width, image.height),
                if size == fit_size {
                    (640, 480)
                } else {
                    (3200, 2400)
                }
            );
            for (x, y, expected) in [
                (image.width / 2, image.height / 2, [30_u8, 68, 229]),
                (image.width * 22 / 100, image.height * 7 / 10, [255; 3]),
            ] {
                let offset = ((y * image.width + x) * 4) as usize;
                assert!(
                    image.rgba[offset..offset + 3]
                        .iter()
                        .zip(expected)
                        .all(|(a, b)| a.abs_diff(b) <= 12)
                );
            }
            println!(
                "in_memory_jpeg trial={} mode={name} backend={} raster={}x{} ms={ms:.3} header_us={} alloc_us={} decode_us={} orient_us={} resize_us={}",
                trial + 1,
                decoded.timings.backend,
                image.width,
                image.height,
                decoded.timings.header.as_micros(),
                decoded.timings.allocate.as_micros(),
                decoded.timings.decode.as_micros(),
                decoded.timings.orient.as_micros(),
                decoded.timings.resize.as_micros()
            );
            let frame = Frame {
                width: image.width as i32,
                height: image.height as i32,
                rgba: glib::Bytes::from_owned(image.rgba),
            };
            if name == "fit" {
                fit = Some(frame);
            } else {
                original = Some(frame);
            }
        }
    }
    if decode_only {
        return;
    }
    gtk::init().unwrap();
    let display = gdk::Display::default().unwrap();
    assert_eq!(display.type_().name(), "GdkX11Display");
    let picture = gtk::Picture::builder().can_shrink(true).build();
    let window = gtk::Window::builder()
        .title("JWM preview stage pilot")
        .default_width(640)
        .default_height(480)
        .child(&picture)
        .build();
    let reset = Frame {
        width: 32,
        height: 32,
        rgba: glib::Bytes::from_owned([222, 30, 42, 255].repeat(32 * 32)),
    };
    reset.bind(&picture);
    let (fit, original) = (fit.unwrap(), original.unwrap());
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(move |_, key, _, _| {
        match key {
            gdk::Key::f => fit.bind(&picture),
            gdk::Key::o => original.bind(&picture),
            gdk::Key::r => reset.bind(&picture),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);
    let event_loop = glib::MainLoop::new(None, false);
    let on_close = event_loop.clone();
    window.connect_close_request(move |_| {
        on_close.quit();
        glib::Propagation::Proceed
    });
    window.present();
    event_loop.run();
}
