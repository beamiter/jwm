//! In-flight Knowledge source scans. A mark can commit after the scanner has
//! read the database. Carry just those changes across the hand-off to GTK.

use super::{
    Root, SourceFile, SpaceId, Store, catalog::ScanOutcome, navigation, project_path, scan_roots,
};
use gtk4::gio;
use jwm_file_core::Cancellation;
use jwm_knowledge::store::SourceMark;
use std::{cell::RefCell, collections::BTreeMap, path::PathBuf, sync::Arc};

type Marks = BTreeMap<PathBuf, Arc<SourceMark>>;

#[derive(Default)]
pub(super) struct Scan {
    cancel: Cancellation,
    changes: RefCell<Marks>,
}

impl Scan {
    pub(super) fn cancel(&self) {
        self.cancel.cancel();
        self.changes.take();
    }

    pub(super) fn committed(&self, mark: &Arc<SourceMark>) {
        self.changes
            .borrow_mut()
            .insert(mark.path.clone(), mark.clone());
    }

    pub(super) async fn run(
        &self,
        space: SpaceId,
        roots: Vec<Root>,
        documents: Vec<(PathBuf, String)>,
    ) -> Result<(ScanOutcome, navigation::Directories), ()> {
        let cancel = self.cancel.clone();
        let (mut outcome, directories) = gio::spawn_blocking(move || {
            let mut outcome = scan_roots(&roots, &documents, &cancel)?;
            let marks = Store::from_environment()
                .and_then(|store| store.source_marks(space))
                .map_err(|_| ())?
                .into_iter()
                .map(|mark| (mark.path.clone(), Arc::new(mark)))
                .collect();
            apply(&mut outcome.files, &marks, &cancel)?;
            let directories = navigation::Directories::build(&outcome.files, &cancel)?;
            Ok::<_, ()>((outcome, directories))
        })
        .await
        .map_err(|_| ())??;
        outcome.files = self.finish(outcome.files).await?;
        Ok((outcome, directories))
    }

    async fn finish(&self, mut files: Vec<SourceFile>) -> Result<Vec<SourceFile>, ()> {
        loop {
            self.cancel.check().map_err(|_| ())?;
            let changes = self.changes.take();
            if changes.is_empty() {
                return Ok(files);
            }
            // Reuse the already sorted inventory and directory index. Only
            // overlapping writes need another pass, without new filesystem I/O.
            let cancel = self.cancel.clone();
            files = gio::spawn_blocking(move || {
                apply(&mut files, &changes, &cancel)?;
                Ok::<_, ()>(files)
            })
            .await
            .map_err(|_| ())??;
        }
    }
}

fn apply(files: &mut [SourceFile], marks: &Marks, cancel: &Cancellation) -> Result<(), ()> {
    if !marks.is_empty() {
        for file in files {
            cancel.check().map_err(|_| ())?;
            if let Some(mark) = marks.get(&file.full) {
                file.mark = mark.clone();
            }
            if let Some(mark) = project_path(file).and_then(|project| marks.get(project)) {
                file.project_mark = mark.clone();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn overlap_keeps_latest_marks_and_scan_results_without_rescanning() {
        let path = std::env::temp_dir().join(format!(
            "jwm-pending-marks-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let project = path.join("Project");
        let first = project.join("a.md");
        let second = project.join("b.md");
        fs::create_dir_all(&project).unwrap();
        fs::write(&first, "A").unwrap();
        fs::write(&second, "B").unwrap();
        let root = Root {
            path: path.clone(),
            identity: jwm_knowledge::local_source::root_identity(&path)
                .unwrap()
                .key_bytes()
                .to_vec(),
        };
        let scan = Scan::default();
        let files = scan_roots(&[root], &[], &scan.cancel).unwrap().files;
        fs::remove_dir_all(&path).unwrap();
        let starred = Arc::new(SourceMark {
            path: first.clone(),
            starred: true,
            ..SourceMark::default()
        });
        let latest = Arc::new(SourceMark {
            path: first.clone(),
            note: "latest".into(),
            ..SourceMark::default()
        });
        let folder = Arc::new(SourceMark {
            path: project,
            starred: true,
            ..SourceMark::default()
        });
        for mark in [&starred, &latest, &folder] {
            scan.committed(mark);
        }
        let context = gtk4::glib::MainContext::new();
        let files = context.block_on(scan.finish(files)).unwrap();
        assert_eq!(files.len(), 2);
        assert!(
            files
                .iter()
                .all(|file| Arc::ptr_eq(&file.project_mark, &folder))
        );
        let saved = files.iter().find(|file| file.full == first).unwrap();
        assert!(Arc::ptr_eq(&saved.mark, &latest));
        assert!(
            files
                .iter()
                .find(|file| file.full == second)
                .unwrap()
                .mark
                .note
                .is_empty()
        );
        scan.cancel();
        assert!(context.block_on(scan.finish(files)).is_err());
    }
}
