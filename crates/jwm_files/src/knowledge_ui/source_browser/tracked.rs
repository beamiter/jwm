//! Read Git's index as bounded metadata, without invoking repository commands.

use gtk4::{self as gtk, prelude::*};
use jwm_content_core::FileVersion;
use jwm_file_core::Cancellation;
use jwm_knowledge::local_source;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::{ffi::OsStringExt, fs::OpenOptionsExt},
    path::{Component, Path, PathBuf},
};

const MAX_INDEX_BYTES: usize = 32 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 64 * 1024 * 1024;
const MAX_REPOSITORIES: usize = 2048;
const MAX_INDEX_ENTRIES: usize = 160_000;

pub(super) struct Pane {
    row: gtk::Box,
    label: gtk::Label,
    pub(super) toggle: gtk::ToggleButton,
}

impl Pane {
    pub(super) fn new() -> Self {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.set_widget_name("jwm-knowledge-git-tracked-results");
        let label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .build();
        label.set_widget_name("jwm-knowledge-git-tracked-summary");
        label.add_css_class("dim-label");
        let toggle = gtk::ToggleButton::with_label("查看 Git 跟踪文件");
        toggle.set_widget_name("jwm-knowledge-git-tracked-toggle");
        row.append(&label);
        row.append(&toggle);
        row.set_visible(false);
        Self { row, label, toggle }
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.row
    }

    pub(super) fn render(&self, matches: usize, total: usize, partial: bool, active: bool) {
        self.row.set_visible(total > 0 || partial || active);
        let summary = if partial {
            format!("Git 跟踪文件 · {matches} 个匹配 / {total} 个文件 · 部分索引无法读取")
        } else {
            format!("Git 跟踪文件 · {matches} 个匹配 / {total} 个文件")
        };
        self.label.set_text(&summary);
        self.toggle.set_active(active);
        self.toggle.set_label(if active {
            "返回资料产物"
        } else {
            "查看 Git 跟踪文件"
        });
    }

    pub(super) fn clear(&self) {
        self.row.set_visible(false);
        self.label.set_text("");
    }
}

struct Index {
    paths: BTreeSet<PathBuf>,
}

pub(super) struct Classifier {
    indexes: BTreeMap<PathBuf, Option<Index>>,
    checked: HashSet<PathBuf>,
    last_parent: PathBuf,
    last_repository: Option<PathBuf>,
    metadata_bytes: usize,
    entries: usize,
    pub(super) incomplete: bool,
}

impl Classifier {
    pub(super) fn new(root: &Path, cancel: &Cancellation) -> Self {
        let mut value = Self {
            indexes: BTreeMap::new(),
            checked: HashSet::new(),
            last_parent: PathBuf::new(),
            last_repository: None,
            metadata_bytes: 0,
            entries: 0,
            incomplete: false,
        };
        // The selected source may be a subdirectory of a working tree.
        for directory in root.ancestors() {
            if value.inspect(directory, cancel) {
                break;
            }
        }
        value
    }

    pub(super) fn inspect(&mut self, directory: &Path, cancel: &Cancellation) -> bool {
        if !self.checked.insert(directory.to_path_buf()) {
            return self.indexes.contains_key(directory);
        }
        if cancel.check().is_err() {
            return false;
        }
        let marker = directory.join(".git");
        let metadata = match fs::symlink_metadata(&marker) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
            Err(_) => {
                self.incomplete = true;
                return false;
            }
        };
        self.last_parent.clear();
        self.last_repository = None;
        if self.indexes.len() >= MAX_REPOSITORIES
            || self.metadata_bytes >= MAX_METADATA_BYTES
            || self.entries >= MAX_INDEX_ENTRIES
        {
            self.incomplete = true;
            self.indexes.insert(directory.to_path_buf(), None);
            return true;
        }
        let remaining_bytes = (MAX_METADATA_BYTES - self.metadata_bytes).min(MAX_INDEX_BYTES);
        let remaining_paths = MAX_INDEX_ENTRIES - self.entries;
        let index = if metadata.is_dir() {
            read_index(
                &marker.join("index"),
                remaining_bytes,
                remaining_paths,
                &mut self.metadata_bytes,
                &mut self.entries,
                cancel,
            )
        } else if metadata.is_file() {
            git_file_directory(&marker).and_then(|directory| {
                read_index(
                    &directory.join("index"),
                    remaining_bytes,
                    remaining_paths,
                    &mut self.metadata_bytes,
                    &mut self.entries,
                    cancel,
                )
            })
        } else {
            Err(io::Error::other(
                "Git metadata is not an ordinary directory or gitfile",
            ))
        };
        self.incomplete |= index.is_err();
        self.indexes.insert(directory.to_path_buf(), index.ok());
        true
    }

    // A nested repository shadows its parent even when its own index was
    // unreadable. Cache the directory lookup, never the result for a file.
    fn repository(&self, parent: &Path) -> Option<&Path> {
        parent.ancestors().find_map(|ancestor| {
            self.indexes
                .get_key_value(ancestor)
                .map(|(path, _)| path.as_path())
        })
    }

    pub(super) fn contains(&mut self, path: &Path) -> bool {
        let Some(parent) = path.parent() else {
            return false;
        };
        if self.indexes.is_empty() {
            return false;
        }
        if self.last_parent.as_os_str() != parent.as_os_str() {
            self.last_repository = self.repository(parent).map(Path::to_path_buf);
            self.last_parent.clear();
            self.last_parent.push(parent);
        }
        let Some(repo) = &self.last_repository else {
            return false;
        };
        self.indexes
            .get(repo)
            .and_then(Option::as_ref)
            .is_some_and(|index| {
                path.strip_prefix(repo)
                    .is_ok_and(|relative| index.paths.contains(relative))
            })
    }

    pub(super) fn paths_within<'a>(&'a self, root: &'a Path) -> impl Iterator<Item = PathBuf> + 'a {
        self.indexes
            .iter()
            .flat_map(|(directory, index)| {
                index.iter().flat_map(move |index| {
                    index
                        .paths
                        .iter()
                        .map(move |path| (directory, directory.join(path)))
                })
            })
            .filter_map(move |(repo, path)| {
                (path.starts_with(root) && self.repository(path.parent()?) == Some(repo.as_path()))
                    .then_some(path)
            })
    }
}

fn stable_bytes(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing metadata parent"))?;
    let witness = local_source::root_identity(parent).map_err(io::Error::other)?;
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let before = input.metadata()?;
    if !before.is_file() || before.len() > limit as u64 {
        return Err(io::Error::other("Git metadata exceeds the read budget"));
    }
    let version = FileVersion::from(&before);
    let mut bytes = Vec::with_capacity(before.len() as usize);
    (&input).take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit
        || FileVersion::from(&input.metadata()?) != version
        || local_source::root_identity(parent).ok() != Some(witness)
        || fs::symlink_metadata(path)
            .ok()
            .as_ref()
            .map(FileVersion::from)
            != Some(version)
    {
        return Err(io::Error::other("Git metadata changed during read"));
    }
    Ok(bytes)
}

fn git_file_directory(marker: &Path) -> io::Result<PathBuf> {
    let bytes = stable_bytes(marker, 4096)?;
    let bytes = bytes
        .strip_prefix(b"gitdir: ")
        .ok_or_else(|| io::Error::other("Invalid gitfile"))?;
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(io::Error::other("Invalid gitfile directory"));
    }
    let path = PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()));
    let path = if path.is_absolute() {
        path
    } else {
        marker.parent().unwrap().join(path)
    };
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    local_source::root_identity(&normalized).map_err(io::Error::other)?;
    let reciprocal = normalized.join("gitdir");
    let linked_worktree = stable_bytes(&reciprocal, 4096)
        .ok()
        .and_then(|bytes| {
            let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
            let path = PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()));
            (path == marker).then_some(())
        })
        .is_some();
    let submodule = marker
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .any(|parent| {
            normalized
                .strip_prefix(parent.join(".git/modules"))
                .is_ok_and(|relative| !relative.as_os_str().is_empty())
        });
    if !linked_worktree && !submodule {
        return Err(io::Error::other(
            "Gitfile does not identify a linked worktree or submodule",
        ));
    }
    Ok(normalized)
}

fn read_index(
    path: &Path,
    max_bytes: usize,
    max_entries: usize,
    observed_bytes: &mut usize,
    observed_entries: &mut usize,
    cancel: &Cancellation,
) -> io::Result<Index> {
    if cancel.check().is_err() {
        return Err(io::Error::other("Cancelled"));
    }
    let bytes = match stable_bytes(path, max_bytes) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Index {
                paths: BTreeSet::new(),
            });
        }
        Err(error) => return Err(error),
    };
    *observed_bytes += bytes.len();
    let entries =
        word(&bytes, 8).ok_or_else(|| io::Error::other("Invalid Git index header"))? as usize;
    *observed_entries += entries.min(max_entries);
    if entries > max_entries {
        return Err(io::Error::other("Git paths exceed the scan budget"));
    }
    // The object format determines the entry's hash width. Validate a complete
    // parse with its matching trailer instead of consulting repository config.
    for hash in [20, 32] {
        if let Some(paths) = parse_index(&bytes, hash, cancel) {
            return Ok(Index { paths });
        }
    }
    Err(io::Error::other("Unsupported or incomplete Git index"))
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

pub(in crate::knowledge_ui) fn parse_index(
    bytes: &[u8],
    hash: usize,
    cancel: &Cancellation,
) -> Option<BTreeSet<PathBuf>> {
    if bytes.get(..4)? != b"DIRC" {
        return None;
    }
    let version = word(bytes, 4)?;
    if !matches!(version, 2..=4) {
        return None;
    }
    let count = word(bytes, 8)? as usize;
    if count > MAX_INDEX_ENTRIES {
        return None;
    }
    let end = bytes.len().checked_sub(hash)?;
    let mut offset: usize = 12;
    let mut paths = BTreeSet::new();
    let mut previous = Vec::<u8>::new();
    for _ in 0..count {
        cancel.check().ok()?;
        let start = offset;
        let flags_at = start.checked_add(40 + hash)?;
        let flags = u16::from_be_bytes(bytes.get(flags_at..flags_at + 2)?.try_into().ok()?);
        let mode = word(bytes, start + 24)?;
        offset = flags_at + 2;
        if flags & 0x4000 != 0 {
            if version < 3 {
                return None;
            }
            offset = offset.checked_add(2)?;
        }
        let remove = if version == 4 {
            let mut byte = *bytes.get(offset)?;
            offset += 1;
            let mut value = usize::from(byte & 0x7f);
            while byte & 0x80 != 0 {
                byte = *bytes.get(offset)?;
                offset += 1;
                value = value
                    .checked_add(1)?
                    .checked_shl(7)?
                    .checked_add(usize::from(byte & 0x7f))?;
                if value > 4096 {
                    return None;
                }
            }
            value
        } else {
            previous.len()
        };
        let suffix_end = bytes
            .get(offset..end)?
            .iter()
            .position(|&byte| byte == 0)?
            .checked_add(offset)?;
        let prefix = previous.len().checked_sub(remove)?;
        let mut path = previous.get(..prefix)?.to_vec();
        path.extend_from_slice(&bytes[offset..suffix_end]);
        if path.len() > 4096
            || path.is_empty()
            || path[0] == b'/'
            || path.split(|&byte| byte == b'/').any(|part| {
                part.is_empty()
                    || part == b"."
                    || part == b".."
                    || part.eq_ignore_ascii_case(b".git")
            })
        {
            return None;
        }
        let recorded_len = usize::from(flags & 0x0fff);
        if recorded_len != 0x0fff && recorded_len != path.len() {
            return None;
        }
        // Submodules and sparse directory placeholders are handled by their own
        // nested index when materialized, never as regular tracked files.
        if mode & 0o170000 == 0o100000 || mode & 0o170000 == 0o120000 {
            paths.insert(PathBuf::from(std::ffi::OsString::from_vec(path.clone())));
        }
        previous = path;
        offset = suffix_end + 1;
        if version < 4 {
            offset = start.checked_add((offset - start + 7) & !7)?;
        }
        if offset > end {
            return None;
        }
    }
    while offset < end {
        let signature = bytes.get(offset..offset + 4)?;
        let length = word(bytes, offset + 4)? as usize;
        if signature == b"link" || signature == b"sdir" || signature[0].is_ascii_lowercase() {
            return None;
        }
        offset = offset.checked_add(8)?.checked_add(length)?;
        if offset > end {
            return None;
        }
    }
    (offset == end).then_some(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(directory: &Path, args: &[&str]) {
        let output = Command::new("/usr/bin/git")
            .arg("-C")
            .arg(directory)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn decodes_worktree_and_nested_indexes_without_running_repository_tools() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-tracked-index-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        fs::create_dir(&directory).unwrap();
        git(&directory, &["init", "-q"]);
        fs::write(directory.join("tracked.md"), "# tracked").unwrap();
        fs::write(directory.join(".gitignore"), "ignored.md\n").unwrap();
        fs::write(directory.join("ignored.md"), "generated").unwrap();
        let raw = std::ffi::OsString::from_vec(b"raw-\xff.md".to_vec());
        fs::write(directory.join(&raw), "raw").unwrap();
        git(&directory, &["add", "."]);
        let nested = directory.join("nested");
        fs::create_dir(&nested).unwrap();
        git(&nested, &["init", "-q"]);
        fs::write(nested.join("tracked.txt"), "nested").unwrap();
        git(&nested, &["add", "."]);
        let cancel = Cancellation::default();
        for version in ["2", "3", "4"] {
            git(&directory, &["update-index", "--index-version", version]);
            let mut classifier = Classifier::new(&directory, &cancel);
            assert!(!classifier.contains(&nested.join("tracked.txt")));
            classifier.inspect(&nested, &cancel);
            assert!(!classifier.incomplete);
            assert!(classifier.contains(&directory.join("tracked.md")));
            assert!(classifier.contains(&directory.join(&raw)));
            assert!(!classifier.contains(&directory.join("ignored.md")));
            assert!(classifier.contains(&nested.join("tracked.txt")));
            let child = directory.join("assets");
            fs::create_dir_all(&child).unwrap();
            assert!(Classifier::new(&child, &cancel).contains(&directory.join("tracked.md")));
        }
        let gitdir = directory.join(".git");
        let moved = directory.join("worktree-metadata");
        fs::rename(&gitdir, &moved).unwrap();
        fs::write(&gitdir, "gitdir: worktree-metadata\n").unwrap();
        fs::write(moved.join("gitdir"), format!("{}\n", gitdir.display())).unwrap();
        assert!(Classifier::new(&directory, &cancel).contains(&directory.join("tracked.md")));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[ignore = "requires an isolated native GTK display and XDG profile"]
    fn native_git_tracked_sources_are_separate_searchable_and_verified() {
        use super::super::catalog::scan_roots;
        use gtk4::{gio, glib};
        use jwm_knowledge::store::Store;
        use std::time::{Duration, Instant};

        fn named(widget: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
            if widget.widget_name() == name {
                return Some(widget.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                if let Some(found) = named(&current, name) {
                    return Some(found);
                }
                child = current.next_sibling();
            }
            None
        }

        fn wait(mut predicate: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !predicate() {
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                assert!(
                    Instant::now() < deadline,
                    "Git source browser did not settle"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG profile"));
        assert!(data.starts_with(std::env::temp_dir()));
        let root = data.join("tracked-source-fixture");
        fs::create_dir_all(root.join("nested")).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join("tracked.md"), "# Tracked working-tree report\n").unwrap();
        fs::write(root.join(".gitignore"), "ignored-generated.md\n").unwrap();
        git(&root, &["add", "."]);
        fs::write(root.join("generated.md"), "# Generated experiment asset\n").unwrap();
        fs::write(
            root.join("ignored-generated.md"),
            "# Ignored generated experiment asset\n",
        )
        .unwrap();
        git(&root.join("nested"), &["init", "-q"]);
        fs::write(root.join("nested/inside.txt"), "Nested tracked body\n").unwrap();
        git(&root.join("nested"), &["add", "."]);
        gtk::init().unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Git metadata parity").unwrap();
        let identity = local_source::root_identity(&root).unwrap();
        store
            .allow_root(space, &root, &identity.key_bytes())
            .unwrap();
        let roots = store.roots(space).unwrap();
        let outcome = scan_roots(&roots, &[], &Cancellation::default()).unwrap();
        assert!(!outcome.git_partial);
        assert_eq!(
            outcome.files.iter().filter(|file| file.git_tracked).count(),
            3
        );
        assert_eq!(
            outcome
                .files
                .iter()
                .filter(|file| !file.git_tracked)
                .count(),
            2
        );
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.NativeGitSourcesAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &root,
            &root,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
        let rows: gtk::ListBox = named(window.upcast_ref(), "jwm-knowledge-source-files")
            .unwrap()
            .downcast()
            .unwrap();
        let toggle: gtk::ToggleButton =
            named(window.upcast_ref(), "jwm-knowledge-git-tracked-toggle")
                .unwrap()
                .downcast()
                .unwrap();
        let query: gtk::Entry = named(window.upcast_ref(), "jwm-knowledge-source-filter")
            .unwrap()
            .downcast()
            .unwrap();
        let summary: gtk::Label = named(window.upcast_ref(), "jwm-knowledge-git-tracked-summary")
            .unwrap()
            .downcast()
            .unwrap();
        let text: gtk::TextView = named(window.upcast_ref(), "jwm-knowledge-source-preview-text")
            .unwrap()
            .downcast()
            .unwrap();
        wait(|| rows.row_at_index(1).is_some() && rows.row_at_index(2).is_none());
        assert!(!toggle.is_active());
        assert!(summary.text().contains("3 个匹配 / 3 个文件"));
        query.set_text("tracked.md");
        wait(|| rows.row_at_index(0).is_none() && summary.text().contains("1 个匹配"));
        toggle.set_active(true);
        wait(|| {
            let buffer = text.buffer();
            rows.row_at_index(0).is_some()
                && rows.row_at_index(1).is_none()
                && buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .contains("Tracked working-tree report")
        });
        query.set_text("nested inside");
        wait(|| {
            let buffer = text.buffer();
            rows.row_at_index(0).is_some()
                && buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .contains("Nested tracked body")
        });
        assert!(store.documents(space, None).unwrap().is_empty());
        window.close();
    }
}
