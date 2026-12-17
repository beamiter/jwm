//! Aggregate once per scan. Folder changes only visit distinct parents.
use super::{BrowseScope, SourceFile};
use jwm_file_core::Cancellation;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(super) struct Directories {
    pub(super) projects: BTreeMap<PathBuf, usize>,
    // Same-named projects in different roots stay distinct.
    parents: BTreeMap<PathBuf, Vec<(PathBuf, usize)>>,
}

impl Directories {
    pub(super) fn build(files: &[SourceFile], cancel: &Cancellation) -> Result<Self, ()> {
        let mut counts = HashMap::<(&Path, &Path), usize>::new();
        for file in files {
            cancel.check().map_err(|_| ())?;
            if let Some(parent) = file.full.parent() {
                *counts.entry((&file.root, parent)).or_default() += 1;
            }
        }
        let mut result = Self::default();
        for ((root, parent), count) in counts {
            if let Ok(relative) = parent.strip_prefix(root)
                && let Some(project) = relative.components().next()
            {
                *result.projects.entry(root.join(project)).or_default() += count;
            }
            result
                .parents
                .entry(root.to_path_buf())
                .or_default()
                .push((parent.to_path_buf(), count));
        }
        Ok(result)
    }

    pub(super) fn children(&self, scope: &BrowseScope) -> BTreeMap<PathBuf, usize> {
        let mut children = BTreeMap::new();
        for (root, parents) in &self.parents {
            let base = scope.folder.as_deref().unwrap_or(root);
            for (parent, count) in parents {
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
        children
    }

    pub(super) fn completions(&self) -> BTreeSet<&Path> {
        let mut paths = BTreeSet::new();
        for (root, parents) in &self.parents {
            for (parent, _) in parents {
                for path in parent.ancestors().take_while(|path| path.starts_with(root)) {
                    if !paths.insert(path) && self.parents.len() == 1 {
                        break;
                    }
                }
            }
        }
        paths
    }
}
