//! Aggregate once per scan. Folder changes only visit distinct parents.
use super::{BrowseScope, Root, SourceFile};
use crate::native_path::{parse_local_address, path_text};
use gtk4::glib;
use jwm_file_core::Cancellation;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

const MAX_SUGGESTIONS: usize = 64;

// GtkEntryCompletion matches normalized, case-folded prefixes. Order the
// complete inventory on the scan worker and only materialize the leading
// matches in GTK. Keep exact spellings distinct even when their keys match.
#[derive(Eq, PartialEq, Ord, PartialOrd)]
struct Address {
    key: Box<str>,
    original: Option<Box<str>>,
}

impl Address {
    fn prefix(text: &str) -> Self {
        let key = if text.is_ascii() {
            text.to_ascii_lowercase().into_boxed_str()
        } else {
            glib::casefold(glib::normalize(text, glib::NormalizeMode::All))
                .as_str()
                .into()
        };
        Self {
            key,
            original: None,
        }
    }

    fn new(path: &Path) -> Self {
        let text = path_text(path).0;
        let mut address = Self::prefix(&text);
        if address.key.as_ref() != text {
            address.original = Some(text.into_boxed_str());
        }
        address
    }

    fn text(&self) -> &str {
        self.original.as_deref().unwrap_or(&self.key)
    }
}

/// Both selectors show the same top-level choices. Prepare their text once
/// on the scan worker and keep paths and labels in a single sorted snapshot.
#[derive(Clone, Default)]
pub(super) struct Choices(Arc<[(PathBuf, String)]>);

impl Choices {
    fn new(counts: BTreeMap<PathBuf, usize>, multiple_roots: bool) -> Self {
        let mut repeated = HashSet::new();
        if multiple_roots {
            let mut seen = HashSet::new();
            for name in counts.keys().filter_map(|path| path.file_name()) {
                if !seen.insert(name) {
                    repeated.insert(name.to_owned());
                }
            }
        }
        Self(
            counts
                .into_iter()
                .map(|(path, count)| {
                    let leaf = path.file_name().unwrap_or_default();
                    let name = jwm_file_core::display_native_name(leaf);
                    let label = if repeated.contains(leaf)
                        && let Some(parent) = path.parent()
                    {
                        format!("{name} · {count} · {}", super::display_path(parent))
                    } else {
                        format!("{name} · {count}")
                    };
                    (path, label)
                })
                .collect(),
        )
    }

    pub(super) fn labels(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(_, label)| label.as_str())
    }

    pub(super) fn path(&self, position: u32) -> Option<&PathBuf> {
        let index = position.checked_sub(1)?;
        self.0.get(index as usize).map(|(path, _)| path)
    }

    pub(super) fn position(&self, path: &Path) -> Option<u32> {
        self.0
            .binary_search_by(|(candidate, _)| candidate.as_path().cmp(path))
            .ok()
            .map(|index| index as u32 + 1)
    }
}

#[derive(Default)]
pub(super) struct Directories {
    pub(super) projects: Choices,
    // Positions in the unmodified inventory, in the same order as the
    // project selector. The picker can count live marks without walking
    // paths and re-grouping all source files on the GTK thread.
    project_members: Vec<Vec<usize>>,
    // Same-named projects in different roots stay distinct.
    parents: BTreeMap<PathBuf, BTreeMap<PathBuf, usize>>,
    addresses: BTreeSet<Address>,
}

impl Directories {
    pub(super) fn build(files: &[SourceFile], cancel: &Cancellation) -> Result<Self, ()> {
        let mut members = HashMap::<(&Path, &Path), Vec<usize>>::new();
        for (index, file) in files.iter().enumerate() {
            cancel.check().map_err(|_| ())?;
            if let Some(parent) = file.full.parent() {
                members.entry((&file.root, parent)).or_default().push(index);
            }
        }
        Self::from_parents(members, cancel)
    }

    fn from_parents(
        members: HashMap<(&Path, &Path), Vec<usize>>,
        cancel: &Cancellation,
    ) -> Result<Self, ()> {
        let mut result = Self::default();
        let mut projects = BTreeMap::<PathBuf, Vec<usize>>::new();
        for ((root, parent), positions) in members {
            let count = positions.len();
            cancel.check().map_err(|_| ())?;
            result
                .parents
                .entry(root.to_path_buf())
                .or_default()
                .insert(parent.to_path_buf(), count);
            if let Ok(relative) = parent.strip_prefix(root)
                && let Some(project) = relative.components().next()
            {
                let group = projects.entry(root.join(project)).or_default();
                if group.is_empty() {
                    *group = positions;
                } else {
                    group.extend(positions);
                }
            }
            for path in parent.ancestors().take_while(|path| path.starts_with(root)) {
                // A previous visit from the same root already added the
                // remaining ancestors. Overlapping roots may end at different depths.
                if !result.addresses.insert(Address::new(path)) && result.parents.len() == 1 {
                    break;
                }
            }
        }
        let counts = projects
            .into_iter()
            .map(|(path, members)| {
                let count = members.len();
                result.project_members.push(members);
                (path, count)
            })
            .collect();
        result.projects = Choices::new(counts, result.parents.len() > 1);
        cancel.check().map_err(|_| ())?;
        Ok(result)
    }

    pub(super) fn groups(&self) -> impl Iterator<Item = (&Path, &[usize])> {
        self.projects
            .0
            .iter()
            .zip(&self.project_members)
            .map(|((path, _), members)| (path.as_path(), members.as_slice()))
    }

    pub(super) fn children(&self, scope: &BrowseScope) -> Choices {
        // Up from a project leaves the single source root explicit.
        // Its direct subfolders are exactly the indexed projects.
        if scope.project.is_none()
            && scope
                .folder
                .as_ref()
                .is_none_or(|folder| self.parents.len() == 1 && self.parents.contains_key(folder))
        {
            return self.projects.clone();
        }
        let mut children = BTreeMap::new();
        for (root, parents) in &self.parents {
            let base = scope.folder.as_deref().unwrap_or(root);
            // Path ordering keeps descendants contiguous. Descending into a
            // leaf must not revisit every sibling in a wide project.
            for (parent, count) in parents
                .range(base.to_owned()..)
                .take_while(|(parent, _)| parent.starts_with(base))
            {
                if scope
                    .project
                    .as_ref()
                    .is_some_and(|project| !parent.starts_with(project))
                {
                    continue;
                }
                if let Ok(relative) = parent.strip_prefix(base)
                    && let Some(child) = relative.components().next()
                {
                    *children.entry(base.join(child)).or_default() += count;
                }
            }
        }
        Choices::new(children, scope.folder.is_none() && self.parents.len() > 1)
    }

    pub(super) fn completions(&self, text: &str) -> impl Iterator<Item = &str> {
        let prefix = Address::prefix(text);
        self.addresses
            .range(&prefix..)
            .take(MAX_SUGGESTIONS)
            .take_while(move |address| address.key.starts_with(&*prefix.key))
            .map(Address::text)
    }

    pub(super) fn resolve(&self, roots: &[Root], text: &str) -> Result<PathBuf, &'static str> {
        const MISSING: &str = "此目录未包含可浏览资料，请检查目录路径。";
        let requested = parse_local_address(text)?;
        if requested
            .components()
            .any(|part| part == Component::ParentDir)
        {
            return Err(MISSING);
        }
        // Enter checks all scanned directories, independent of the popup's
        // limit. Only a registered root can be selected without any files.
        let mut candidates = roots.iter().filter_map(|root| {
            let candidate = root.path.join(&requested);
            if !candidate.starts_with(&root.path) {
                return None;
            }
            let path = candidate.components().collect::<PathBuf>();
            (path == root.path || self.addresses.contains(&Address::new(&path))).then_some(path)
        });
        let path = candidates.next().ok_or(MISSING)?;
        if candidates.any(|other| other != path) {
            return Err("多个来源包含此目录，请输入绝对路径。");
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(path: &str) -> Root {
        Root {
            path: PathBuf::from(path),
            identity: Vec::new(),
        }
    }

    fn indexed(paths: &[(&Path, PathBuf)]) -> Directories {
        let mut members = HashMap::<_, Vec<usize>>::new();
        for (index, (root, parent)) in paths.iter().enumerate() {
            members
                .entry((*root, parent.as_path()))
                .or_default()
                .push(index);
        }
        Directories::from_parents(members, &Cancellation::default()).unwrap()
    }

    #[test]
    fn returning_to_the_only_root_reuses_the_indexed_folder_choices() {
        let root = Path::new("/alpha");
        let directories = indexed(&[
            (root, root.to_owned()),
            (root, root.join("one")),
            (root, root.join("one/more")),
            (root, root.join("two")),
        ]);
        let mut scope = BrowseScope {
            folder: Some(root.to_path_buf()),
            ..BrowseScope::default()
        };
        let children = directories.children(&scope);
        assert_eq!(
            children.labels().collect::<Vec<_>>(),
            ["one · 2", "two · 1"]
        );
        assert!(Arc::ptr_eq(&children.0, &directories.projects.0));

        scope.project = Some(root.join("one"));
        assert_eq!(
            directories.children(&scope).labels().collect::<Vec<_>>(),
            ["one · 2"]
        );
    }

    #[test]
    fn same_named_projects_show_their_roots_and_descendants_exclude_adjacent_prefixes() {
        let a = Path::new("/alpha");
        let b = Path::new("/beta");
        let directories = indexed(&[
            (a, a.join("work/data")),
            (a, a.join("work/data/tables")),
            (a, a.join("work-archive/data")),
            (b, b.join("work/other")),
            (b, b.join("work/plots")),
        ]);
        let mut scope = BrowseScope::default();
        assert_eq!(
            directories.children(&scope).labels().collect::<Vec<_>>(),
            ["work · 2 · /alpha", "work-archive · 1", "work · 2 · /beta"]
        );
        let groups = directories
            .groups()
            .map(|(path, members)| {
                let mut sorted = members.to_vec();
                sorted.sort_unstable();
                (path.to_owned(), sorted)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            groups,
            [
                (a.join("work"), vec![0, 1]),
                (a.join("work-archive"), vec![2]),
                (b.join("work"), vec![3, 4]),
            ]
        );
        scope.folder = Some(a.to_owned());
        assert_eq!(
            directories.children(&scope).labels().collect::<Vec<_>>(),
            ["work · 2", "work-archive · 1"]
        );
        scope.folder = Some(a.join("work"));
        assert_eq!(
            directories.children(&scope).labels().collect::<Vec<_>>(),
            ["data · 2"]
        );
        scope.folder = Some(a.join("work/data"));
        assert_eq!(
            directories.children(&scope).labels().collect::<Vec<_>>(),
            ["tables · 1"]
        );
    }

    #[test]
    fn folder_prefixes_fold_case_but_enter_requires_an_exact_unambiguous_match() {
        let roots = [root("/reports"), root("/other")];
        let base = roots[0].path.as_path();
        let mut parents = roots
            .iter()
            .map(|root| (root.path.as_path(), root.path.join("Scope/Résumé")))
            .collect::<Vec<_>>();
        parents
            .extend((0..1024).map(|index| (base, base.join(format!("Scope/folder-{index:04}")))));
        let directories = indexed(&parents);
        assert_eq!(
            directories.completions("/REPORTS/scope/folder").count(),
            MAX_SUGGESTIONS
        );
        assert_eq!(
            directories.completions("/reports/scope/folder-102").count(),
            4
        );
        assert_eq!(
            directories
                .completions("/reports/scope/re\u{301}")
                .collect::<Vec<_>>(),
            ["/reports/Scope/Résumé"]
        );
        let resolve = |text| directories.resolve(&roots, text);
        let last = base.join("Scope/folder-1023");
        assert_eq!(resolve("./Scope/folder-1023/").unwrap(), last);
        assert_eq!(resolve("file:///reports/Scope/folder-1023").unwrap(), last);
        assert_eq!(
            resolve("/other/Scope").unwrap(),
            PathBuf::from("/other/Scope")
        );
        for invalid in [
            "Scope",
            "/reports/scope/folder-1023",
            "/reports/Scope/folder-1024",
            "/reports/Scope/../Scope",
            "/",
            "https://example.org/reports/Scope",
            "file://remote/reports/Scope",
            "file:///reports/Scope/%zz",
        ] {
            assert!(resolve(invalid).is_err(), "{invalid}");
        }
        assert!(directories.resolve(&roots[1..], "/reports/Scope").is_err());
    }

    #[test]
    #[ignore = "requires an isolated native GTK display and XDG profile"]
    fn native_folder_completion_limits_gtk_rows_for_100k_directories() {
        use super::super::{Preferences, tests::wait};
        use crate::knowledge_ui::tests::find;
        use gtk4::prelude::*;
        use std::time::Instant;

        gtk4::init().unwrap();
        let pane = super::super::Pane::new();
        let window = gtk4::Window::builder()
            .child(&pane.page)
            .default_width(720)
            .default_height(800)
            .build();
        pane.filter_drawer_toggle.set_active(true);
        window.present();
        wait(|| pane.project.is_mapped());
        let project_model = pane.project.model().unwrap();
        let folder_model = pane.folder.model().unwrap();
        let root = Path::new("/tmp/project/reports");
        let parents = (0..100_000)
            .map(|index| (root, root.join(format!("folder-{index:05}"))))
            .collect::<Vec<_>>();
        let start = Instant::now();
        let directories = indexed(&parents);
        drop(parents);
        eprintln!("knowledge-100k-folders index={:?}", start.elapsed());
        let start = Instant::now();
        pane.install_directories(directories);
        eprintln!("knowledge-100k-folders projects={:?}", start.elapsed());
        let start = Instant::now();
        let mut settings = Preferences::default();
        pane.render_navigation(&settings);
        eprintln!("knowledge-100k-folders children={:?}", start.elapsed());
        let initial = {
            let directories = pane.directories.borrow();
            assert!(Arc::ptr_eq(
                &directories.projects.0,
                &pane.folders.borrow().0
            ));
            assert!(
                directories
                    .groups()
                    .enumerate()
                    .all(|(index, (_, rows))| rows == [index])
            );
            Arc::downgrade(&directories.projects.0)
        };
        for selector in [&pane.project, &pane.folder] {
            assert_eq!(
                selector.property::<gtk4::AccessibleRole>("accessible-role"),
                gtk4::AccessibleRole::ComboBox
            );
            assert!(selector.enables_search());
            assert_eq!(selector.model().unwrap().n_items(), 100_001);
            selector.set_selected(100_000);
            let item = selector
                .selected_item()
                .and_downcast::<gtk4::StringObject>()
                .unwrap();
            assert_eq!(item.string(), "folder-99999 · 1");
        }
        let last = root.join("folder-99999");
        assert_eq!(
            pane.directories.borrow().projects.path(100_000),
            Some(&last)
        );
        assert_eq!(pane.folders.borrow().path(100_000), Some(&last));
        // Merely enabling GTK's search field can leave every row visible
        // when the dropdown has no expression for the item text.
        pane.project.set_selected(0);
        let toggle = find::<gtk4::ToggleButton>(pane.project.upcast_ref(), &|_| true).unwrap();
        let search = find::<gtk4::SearchEntry>(pane.project.upcast_ref(), &|_| true).unwrap();
        let rows = find::<gtk4::ListView>(pane.project.upcast_ref(), &|_| true).unwrap();
        // A Wayland popup grab needs a real seat serial. A private input
        // driver can supply the keys. Other Wayland runs exercise the same
        // filter and activation without requesting an unsolicited grab.
        let driver = std::env::var_os("JWM_FILES_PROJECT_KEYS_PRIVATE_DISPLAY");
        if let Some(display) = &driver {
            assert_eq!(std::env::var_os("WAYLAND_DISPLAY").as_ref(), Some(display));
            wait(|| window.is_active());
            assert!(toggle.grab_focus());
            eprintln!("JWM_FILES_PROJECT_PICKER_FOCUSED");
            wait(|| search.is_mapped());
        } else if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
            toggle.set_active(true);
            wait(|| search.is_mapped());
        }
        let popup = search.is_mapped();
        let start = Instant::now();
        if driver.is_some() {
            eprintln!("JWM_FILES_PROJECT_PICKER_OPEN");
        } else {
            search.set_text("folder-99999");
        }
        wait(|| search.text() == "folder-99999" && rows.model().unwrap().n_items() == 1);
        if driver.is_some() {
            eprintln!("JWM_FILES_PROJECT_PICKER_MATCH");
        } else {
            rows.emit_by_name::<()>("activate", &[&0u32]);
        }
        wait(|| pane.project.selected() == 100_000 && !search.is_mapped());
        eprintln!(
            "knowledge-100k-folders popup={popup} search_and_select={:?}",
            start.elapsed()
        );
        if driver.is_some() {
            // Tab from the closed menu must reach the next control in
            // this window after the compositor restores keyboard focus.
            eprintln!("JWM_FILES_PROJECT_PICKER_SELECTED");
            wait(|| pane.project_picker.has_focus());
            eprintln!("JWM_FILES_PROJECT_PICKER_FOCUS_RETURNED");
        }
        for (text, expected) in [
            ("/tmp/project/reports", MAX_SUGGESTIONS),
            ("/tmp/project/reports/folder-9999", 10),
            ("/tmp/project/reports/folder-99999", 1),
            ("", 0),
        ] {
            let start = Instant::now();
            pane.folder_path.set_text(text);
            pane.suggest_folders(text);
            pane.folder_path.completion().unwrap().complete();
            let actual = pane.folder_completion.iter_n_children(None);
            assert_eq!(actual, expected as i32);
            eprintln!(
                "knowledge-100k-folders gtk_rows={actual} interaction={:?}",
                start.elapsed()
            );
        }
        settings.scope.folder = Some(last.clone());
        settings.scope.project = Some(last.clone());
        let start = Instant::now();
        pane.render_navigation(&settings);
        eprintln!("knowledge-100k-folders descend={:?}", start.elapsed());
        assert_eq!(pane.project.selected(), 100_000);
        assert_eq!(pane.folder.model().unwrap().n_items(), 1);
        assert!(!pane.folder.enables_search());
        // Up from the last project returns to the explicit source path.
        // Its first row changes, while its 100,000 children stay the same.
        let mut top = Preferences::default();
        top.scope.folder = Some(root.to_owned());
        let start = Instant::now();
        pane.render_navigation(&top);
        eprintln!("knowledge-100k-folders up={:?}", start.elapsed());
        assert_eq!(pane.folder.model().unwrap(), folder_model);
        assert_eq!(folder_model.n_items(), 100_001);
        assert!(pane.folder.enables_search());
        assert_eq!(pane.folder.selected(), 0);
        assert_eq!(
            pane.folder
                .selected_item()
                .and_downcast::<gtk4::StringObject>()
                .unwrap()
                .string(),
            "reports"
        );
        assert_eq!(pane.folders.borrow().path(100_000), Some(&last));
        assert_eq!(pane.project.selected(), 0);
        pane.render_navigation(&settings);
        assert_eq!(pane.project.selected(), 100_000);

        // The selected project moves from the last of 100,000 rows to
        // the second of three. Preserve its native path across refresh.
        let reordered = indexed(&[
            (root, root.join("alpha")),
            (root, last.clone()),
            (root, root.join("zeta")),
        ]);
        pane.install_directories(reordered);
        pane.render_navigation(&settings);
        assert!(
            initial.upgrade().is_none(),
            "the old directory snapshot is still retained"
        );
        assert_eq!(pane.project.model().unwrap(), project_model);
        assert_eq!(project_model.n_items(), 4);
        assert!(!pane.project.enables_search());
        assert_eq!(pane.project.selected(), 2);
        assert_eq!(pane.directories.borrow().projects.path(2), Some(&last));
        assert_eq!(
            pane.directories.borrow().groups().nth(1),
            Some((last.as_path(), &[1usize][..]))
        );
        window.close();
    }
}
