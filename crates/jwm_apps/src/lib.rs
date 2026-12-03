//! Native JWM applications: Cairo/Pango scenes on X11 and Wayland software surfaces.
use jwm_content_core::image_collection::{CLI_PREFIX, ImageCollection};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

mod app;
mod editor;
mod find;
mod host;
pub mod notes;
mod preview;
mod theme;
mod ui;
pub mod viewer;

pub fn run(id: &str, name: &str, notes: bool) -> ExitCode {
    let mut paths = Vec::new();
    let mut literal = false;
    let mut collection = None;
    for argument in std::env::args_os().skip(1) {
        if !literal && argument == "--" {
            literal = true;
            continue;
        }
        if !literal && argument == "--version" {
            println!("{name} {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        if !literal && (argument == "--help" || argument == "-h") {
            println!(
                "Usage: {name} [--] [FILE…]\nNative JWM {}",
                if notes {
                    "notes and UTF-8 text editor"
                } else {
                    "image viewer"
                }
            );
            return ExitCode::SUCCESS;
        }
        if !notes
            && !literal
            && let Some(value) = argument
                .to_str()
                .and_then(|value| value.strip_prefix(CLI_PREFIX))
        {
            if collection.replace(value.to_owned()).is_some() {
                eprintln!("{name}: multiple image collection options");
                return ExitCode::FAILURE;
            }
            continue;
        }
        paths.push(PathBuf::from(argument));
    }
    let collection = match collection {
        Some(value) => {
            let Some(collection) = ImageCollection::decode(&value, paths.len()) else {
                eprintln!("{name}: invalid image collection");
                return ExitCode::FAILURE;
            };
            Some(collection)
        }
        None => None,
    };
    match host::run(id, notes, paths, collection) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{name}: {error}");
            ExitCode::FAILURE
        }
    }
}

pub fn note_title(text: &str) -> String {
    text.lines()
        .find(|line| {
            !line.trim().is_empty()
                && !((line.starts_with("<!-- jwm-document-id: ")
                    || line.starts_with("<!-- jwm-tags: ")
                    || line.starts_with("<!-- jwm-block-id: "))
                    && line.ends_with(" -->"))
        })
        .map(|line| line.trim().chars().take(48).collect())
        .unwrap_or_else(|| "未命名备忘录".into())
}

pub fn image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png"
                    | "jpg"
                    | "jpeg"
                    | "jpe"
                    | "gif"
                    | "webp"
                    | "bmp"
                    | "ico"
                    | "tif"
                    | "tiff"
                    | "pnm"
                    | "ppm"
                    | "pgm"
                    | "pbm"
                    | "pam"
            )
        })
}

pub fn neighbors(path: &Path) -> Vec<PathBuf> {
    neighbors_from(path, Path::new("."))
}

fn neighbors_from(path: &Path, current_dir: &Path) -> Vec<PathBuf> {
    neighbors_from_until_cancelled(path, current_dir, || false).unwrap_or_default()
}

fn neighbors_until_cancelled(path: &Path, cancelled: impl Fn() -> bool) -> Option<Vec<PathBuf>> {
    neighbors_from_until_cancelled(path, Path::new("."), cancelled)
}

fn neighbors_from_until_cancelled(
    path: &Path,
    current_dir: &Path,
    cancelled: impl Fn() -> bool,
) -> Option<Vec<PathBuf>> {
    if cancelled() {
        return None;
    }
    let mut paths = Vec::new();
    // A bare filename has an empty parent; reading it directly fails.
    if let Some(parent) = path.parent()
        && let Ok(entries) = std::fs::read_dir(current_dir.join(parent))
    {
        for entry in entries {
            if cancelled() {
                return None;
            }
            let Ok(entry) = entry else {
                continue;
            };
            let name = entry.file_name();
            if !image_path(Path::new(&name)) {
                continue;
            }
            // Directory entries usually carry their type already. Only ask
            // for target metadata on a symlink or if the type lookup fails.
            let is_file = match entry.file_type() {
                Ok(kind) if !kind.is_symlink() => kind.is_file(),
                _ => entry.path().is_file(),
            };
            if is_file {
                paths.push(parent.join(name));
            }
        }
    }
    if cancelled() {
        return None;
    }
    // Always retain an explicitly opened image, including extensionless files.
    if !paths.iter().any(|candidate| candidate == path) {
        paths.push(path.to_path_buf());
    }
    paths.sort_by_cached_key(|path| {
        let name = path.file_name().unwrap_or_default();
        // Keep case-insensitive browsing and compare embedded numbers
        // naturally. The raw name breaks ties without changing any path.
        (
            gio::glib::FilenameCollationKey::from(name.to_string_lossy().to_lowercase()),
            name.to_owned(),
        )
    });
    (!cancelled()).then_some(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_title_uses_first_nonempty_line_and_bounds_characters() {
        assert_eq!(note_title("\n  购物清单  \n牛奶"), "购物清单");
        assert_eq!(note_title(" \n"), "未命名备忘录");
        assert_eq!(note_title(&"备".repeat(100)).chars().count(), 48);
    }

    #[test]
    fn image_types_match_supported_decoders() {
        assert!(image_path(Path::new("holiday.JPEG")));
        assert!(image_path(Path::new("photo.webp")));
        assert!(!image_path(Path::new("script.svg")));
        assert!(!image_path(Path::new("notes.txt")));
    }

    #[test]
    fn obsolete_neighbor_scan_can_stop_before_an_entry_is_processed() {
        let directory =
            std::env::temp_dir().join(format!("jwm-image-cancel-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        for index in 0..12 {
            std::fs::write(directory.join(format!("shot{index}.png")), b"").unwrap();
        }
        let checks = std::cell::Cell::new(0);
        let result = neighbors_from_until_cancelled(Path::new("shot0.png"), &directory, || {
            checks.set(checks.get() + 1);
            checks.get() == 4
        });
        assert!(result.is_none());
        assert_eq!(checks.get(), 4);
    }

    #[test]
    fn bare_image_path_discovers_siblings_without_duplicating_the_open_file() {
        use std::os::unix::fs::symlink;

        let folder =
            std::env::temp_dir().join(format!("jwm-image-relative-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(folder.clone());
        for name in ["shot2.png", "shot10.png", "not-an-image.txt"] {
            std::fs::write(folder.join(name), b"").unwrap();
        }
        std::fs::create_dir(folder.join("album.png")).unwrap();
        symlink("shot2.png", folder.join("shot1.png")).unwrap();
        symlink("album.png", folder.join("directory-link.png")).unwrap();
        symlink("missing.png", folder.join("broken-link.png")).unwrap();

        assert_eq!(
            neighbors_from(Path::new("shot2.png"), &folder),
            vec![
                PathBuf::from("shot1.png"),
                PathBuf::from("shot2.png"),
                PathBuf::from("shot10.png"),
            ]
        );
    }

    #[test]
    fn discovered_images_use_numeric_order_and_keep_original_paths() {
        use std::{fs, os::unix::ffi::OsStrExt};

        let folder = std::env::temp_dir().join(format!("jwm-image-order-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(folder.clone());
        let opened = folder.join("extensionless");
        for name in [
            "Shot10.png",
            "shot2.png",
            "Shot2.png",
            "shot1.png",
            "shot02.png",
            "截图10.png",
            "截图2.png",
            "截图1.png",
            "ignored.txt",
            "extensionless",
        ] {
            fs::write(folder.join(name), b"").unwrap();
        }
        let invalid_a = folder.join(std::ffi::OsStr::from_bytes(b"raw-\xfe.png"));
        let invalid_b = folder.join(std::ffi::OsStr::from_bytes(b"raw-\xff.png"));
        fs::write(&invalid_b, b"").unwrap();
        fs::write(&invalid_a, b"").unwrap();

        let ordered = neighbors(&opened);
        let pos = |name: &Path| ordered.iter().position(|path| path == name).unwrap();
        let index = |name: &str| pos(&folder.join(name));
        assert!(index("shot1.png") < index("shot2.png"));
        assert!(index("shot2.png") < index("Shot10.png"));
        assert!(index("Shot2.png") < index("shot2.png"));
        assert!(index("shot1.png") < index("shot02.png"));
        assert!(index("shot02.png") < index("Shot10.png"));
        assert!(index("截图1.png") < index("截图2.png"));
        assert!(index("截图2.png") < index("截图10.png"));
        assert!(pos(&invalid_a) < pos(&invalid_b));
        assert_eq!(ordered.iter().filter(|path| *path == &opened).count(), 1);
        assert!(!ordered.contains(&folder.join("ignored.txt")));
    }
}
