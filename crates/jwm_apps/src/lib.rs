//! Native JWM applications: Cairo/Pango scenes on X11 and Wayland software surfaces.
use jwm_knowledge::notes_member::{NotesMemberVersion, RegisteredNotesRoute};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::ExitCode,
};

mod app;
mod editor;
mod find;
mod host;
pub mod notes;
mod notes_media;
mod notes_recording;
mod notes_scope;
mod picture_capture;
mod preview;
mod theme;
mod ui;
pub mod viewer;
mod worker_wake;

pub fn run(id: &str, name: &str, notes: bool) -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if !notes
        && arguments
            .first()
            .is_some_and(|arg| arg == "--knowledge-capture")
    {
        let result = picture_capture::CaptureReply::parse(&arguments)
            .map_err(|error| -> Box<dyn std::error::Error> { error.into() })
            .and_then(|(reply, path)| {
                host::run(id, false, vec![path], None, None, None, Some(reply))
            });
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{name}: {error}");
                ExitCode::FAILURE
            }
        };
    }

    let launch = match parse_launch(notes, arguments) {
        Ok(launch) => launch,
        Err(error) => {
            eprintln!("{name}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let Launch::Open {
        notebook,
        paths,
        verification,
        registered_route,
    } = launch
    else {
        match launch {
            Launch::Version => println!("{name} {}", env!("CARGO_PKG_VERSION")),
            Launch::Help if notes => println!(
                "Usage: {name} [--] [FILE…]\n       {name} --notebook DIR [--expect-member TOKEN] [-- FILE]\nNative JWM Notes · UTF-8, Markdown, HTML, TSX, MD5 and local media"
            ),
            Launch::Help => println!("Usage: {name} [--] [FILE…]\nNative JWM image viewer"),
            Launch::Open { .. } => unreachable!(),
        }
        return ExitCode::SUCCESS;
    };
    let result = (|| {
        let scope = notebook
            .as_deref()
            .map(notes_scope::NotebookScope::open)
            .transpose()?;
        host::run(
            id,
            notes,
            paths,
            scope,
            verification,
            registered_route,
            None,
        )
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{name}: {error}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Launch {
    Open {
        notebook: Option<PathBuf>,
        paths: Vec<PathBuf>,
        verification: Option<NotesMemberVersion>,
        registered_route: Option<RegisteredNotesRoute>,
    },
    Help,
    Version,
}

fn parse_launch(
    notes: bool,
    arguments: impl IntoIterator<Item = OsString>,
) -> Result<Launch, &'static str> {
    let mut arguments = arguments.into_iter();
    let mut paths = Vec::new();
    let mut notebook = None;
    let mut verification = None;
    let mut registered_route = None;
    let mut literal = false;
    while let Some(argument) = arguments.next() {
        if !literal && argument == "--" {
            literal = true;
            continue;
        }
        if !literal && argument == "--version" {
            return Ok(Launch::Version);
        }
        if !literal && (argument == "--help" || argument == "-h") {
            return Ok(Launch::Help);
        }
        if notes && !literal && argument == "--notebook" {
            if notebook.is_some() {
                return Err("specify --notebook only once");
            }
            notebook = Some(PathBuf::from(
                arguments
                    .next()
                    .filter(|value| !value.is_empty() && value != "--")
                    .ok_or("--notebook requires an existing directory")?,
            ));
            continue;
        }
        if notes && !literal && argument == "--expect-member" {
            if verification.is_some() {
                return Err("specify --expect-member only once");
            }
            verification = Some(
                arguments
                    .next()
                    .and_then(|token| NotesMemberVersion::decode(token.to_str()?))
                    .ok_or("--expect-member requires a valid notebook member version")?,
            );
            continue;
        }
        if notes && !literal && argument == "--registered-note-route" {
            if registered_route.is_some() {
                return Err("specify --registered-note-route only once");
            }
            registered_route = Some(
                arguments
                    .next()
                    .and_then(|token| RegisteredNotesRoute::decode(token.to_str()?))
                    .ok_or("--registered-note-route requires a valid registered route")?,
            );
            continue;
        }
        paths.push(PathBuf::from(argument));
    }
    if notebook.is_some() && paths.len() > 1 {
        return Err("--notebook accepts at most one file");
    }
    if verification.is_some() && (notebook.is_none() || paths.len() != 1) {
        return Err("--expect-member requires --notebook and one file");
    }
    if registered_route.is_some() && verification.is_none() {
        return Err("--registered-note-route requires --expect-member");
    }
    Ok(Launch::Open {
        notebook,
        paths,
        verification,
        registered_route,
    })
}

pub fn note_title(text: &str) -> String {
    text.lines()
        .find(|line| !line.trim().is_empty() && !jwm_knowledge::markdown::is_metadata_line(line))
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
    fn notebook_option_is_explicit_and_preserves_literal_raw_paths() {
        use std::os::unix::ffi::OsStringExt as _;
        let raw = OsString::from_vec(b"\xff.md".to_vec());
        let args = [
            "--notebook".into(),
            "research".into(),
            "--".into(),
            raw.clone(),
        ];
        assert_eq!(
            parse_launch(true, args).unwrap(),
            Launch::Open {
                notebook: Some(PathBuf::from("research")),
                paths: vec![PathBuf::from(raw)],
                verification: None,
                registered_route: None,
            }
        );
        assert_eq!(
            parse_launch(true, ["--".into(), "--notebook".into()]).unwrap(),
            Launch::Open {
                notebook: None,
                paths: vec![PathBuf::from("--notebook")],
                verification: None,
                registered_route: None,
            }
        );
        assert_eq!(
            parse_launch(false, ["--notebook".into()]).unwrap(),
            Launch::Open {
                notebook: None,
                paths: vec![PathBuf::from("--notebook")],
                verification: None,
                registered_route: None,
            }
        );
        assert!(parse_launch(true, ["--notebook".into(), "--".into()]).is_err());
        assert!(
            parse_launch(
                true,
                [
                    "--notebook".into(),
                    "research".into(),
                    "one".into(),
                    "two".into()
                ]
            )
            .is_err()
        );
    }

    #[test]
    fn verified_notes_launch_requires_a_notebook_and_a_single_member() {
        let verification = NotesMemberVersion {
            root: (3, 5),
            file: [6; 56],
        };
        let token = verification.encode();
        assert_eq!(
            parse_launch(
                true,
                [
                    "--expect-member".into(),
                    token.clone().into(),
                    "--notebook".into(),
                    "research".into(),
                    "--".into(),
                    "note.md".into(),
                ]
            )
            .unwrap(),
            Launch::Open {
                notebook: Some(PathBuf::from("research")),
                paths: vec![PathBuf::from("note.md")],
                verification: Some(verification),
                registered_route: None,
            }
        );
        assert!(
            parse_launch(
                true,
                [
                    "--expect-member".into(),
                    token.clone().into(),
                    "note.md".into()
                ]
            )
            .is_err()
        );
        assert!(
            parse_launch(
                true,
                [
                    "--notebook".into(),
                    "research".into(),
                    "--expect-member".into(),
                    token.into()
                ]
            )
            .is_err()
        );
    }

    #[test]
    fn registered_notes_route_requires_verified_member_and_is_not_a_path() {
        let route = "jwm-notes-route-v1:12/7:0123456789abcdef0123456789abcdef";
        let token = NotesMemberVersion {
            root: (3, 5),
            file: [6; 56],
        }
        .encode();
        let args = [
            "--notebook",
            "research",
            "--expect-member",
            &token,
            "--registered-note-route",
            route,
            "--",
            "note.md",
        ];
        let Launch::Open {
            registered_route, ..
        } = parse_launch(true, args.map(OsString::from)).unwrap()
        else {
            panic!("expected launch")
        };
        assert_eq!(registered_route.unwrap().encode(), route);
        assert!(
            parse_launch(
                true,
                [
                    "--notebook",
                    "research",
                    "--registered-note-route",
                    route,
                    "--",
                    "note.md"
                ]
                .map(OsString::from)
            )
            .is_err()
        );
        assert!(
            parse_launch(
                true,
                [
                    "--notebook",
                    "research",
                    "--expect-member",
                    &token,
                    "--registered-note-route",
                    "malformed",
                    "--",
                    "note.md"
                ]
                .map(OsString::from)
            )
            .is_err()
        );
    }

    #[test]
    fn unicode_title_uses_first_nonempty_line_and_bounds_characters() {
        assert_eq!(note_title("\n  购物清单  \n牛奶"), "购物清单");
        assert_eq!(note_title(" \n"), "未命名备忘录");
        assert_eq!(note_title(&"备".repeat(100)).chars().count(), 48);
        assert_eq!(note_title("<!-- jwm-tags: work -->"), "未命名备忘录");
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            note_title(&jwm_knowledge::markdown::with_identity("", id)),
            "未命名备忘录"
        );
        let (anchored, _, _) = jwm_knowledge::blocks::anchor("# Heading\n", 1).unwrap();
        assert_eq!(note_title(&anchored), note_title("# Heading\n"));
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
