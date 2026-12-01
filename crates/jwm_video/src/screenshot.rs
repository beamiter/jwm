//! Frozen video-paintable captures and atomic, no-replace PNG publication.
use gtk::prelude::*;
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::Write,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::Path,
};

#[derive(Clone)]
pub struct Screenshot {
    texture: gtk::gdk::Texture,
}
impl Screenshot {
    /// Capture only video content, including its native subtitle overlays.
    pub fn capture(
        paintable: &impl IsA<gtk::gdk::Paintable>,
        renderer: &impl IsA<gtk::gsk::Renderer>,
    ) -> Result<Self, String> {
        if !gtk::is_initialized_main_thread() {
            return Err("Capture requires the GTK main thread".into());
        }
        let width = paintable.intrinsic_width();
        let height = paintable.intrinsic_height();
        if width <= 0 || height <= 0 {
            return Err("Wait for a visible video frame".into());
        }
        if width > 8192 || height > 8192 || i64::from(width) * i64::from(height) > 3840 * 2160 {
            return Err("Screenshot exceeds the 3840×2160 pixel budget".into());
        }
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(&snapshot, f64::from(width), f64::from(height));
        let node = snapshot
            .to_node()
            .ok_or("The video has no displayed content")?;
        let texture = renderer.render_texture(
            &node,
            Some(&gtk::graphene::Rect::new(
                0.,
                0.,
                width as f32,
                height as f32,
            )),
        );
        // GDK GL texture download may require the owning GTK GL context on
        // X11/Mesa. Read back once here; PNG encoding and file IO then use an
        // immutable CPU texture on the worker, independent of that context.
        let stride = width as usize * 4;
        let mut pixels = vec![0u8; stride * height as usize];
        texture.download(&mut pixels, stride);
        let format = if cfg!(target_endian = "little") {
            gtk::gdk::MemoryFormat::B8g8r8a8Premultiplied
        } else {
            gtk::gdk::MemoryFormat::A8r8g8b8Premultiplied
        };
        let texture = gtk::gdk::MemoryTexture::new(
            width,
            height,
            format,
            &gtk::glib::Bytes::from_owned(pixels),
            stride,
        )
        .upcast();
        Ok(Self { texture })
    }

    pub fn texture(&self) -> &gtk::gdk::Texture {
        &self.texture
    }

    /// Encode the frozen texture and atomically link a synced anonymous file.
    /// An existing path, including a symlink, is always preserved.
    pub fn save_new(&self, path: &Path) -> Result<(), String> {
        let png = self.texture.save_to_png_bytes();
        if png.len() > 64 * 1024 * 1024 {
            return Err("Encoded screenshot exceeds 64 MiB".into());
        }
        let leaf = path.file_name().ok_or("Choose a screenshot filename")?;
        let leaf = CString::new(leaf.as_bytes()).map_err(|_| "Invalid screenshot filename")?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()
            .map_err(|error| error.to_string())?;
        let selected = fs::metadata(&parent).map_err(|error| error.to_string())?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&parent)
            .map_err(|error| error.to_string())?;
        let opened = directory.metadata().map_err(|error| error.to_string())?;
        if (selected.dev(), selected.ino()) != (opened.dev(), opened.ino()) {
            return Err("Screenshot directory changed while opening".into());
        }
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                c".".as_ptr(),
                libc::O_TMPFILE | libc::O_RDWR | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(format!(
                "Atomic screenshot staging is unavailable · {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(png.as_ref())
            .map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        let source = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        if unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                source.as_ptr(),
                directory.as_raw_fd(),
                leaf.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        } != 0
        {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                return Err("Screenshot destination already exists; choose another name".into());
            }
            return Err(error.to_string());
        }
        directory.sync_all().map_err(|error| {
            format!("Screenshot published; directory durability could not be verified · {error}")
        })
    }
}
