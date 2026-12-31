use super::*;

fn request(query: &str) -> Request {
    Request {
        query: terms(query),
        revision: 42,
        cancelled: Arc::new(AtomicBool::new(false)),
    }
}

fn run(scope: &mut Scope<'_>, query: &str) -> SearchResult {
    let mut answer = None;
    scope.scan(&request(query), |result| answer = Some(result.clone()));
    let result = answer.unwrap();
    assert_eq!(result.scanned, scope.paths.len());
    result
}

#[test]
fn name_refinement_keeps_unreadable_metadata_misses_and_rows_past_the_cap() {
    let dir = std::env::temp_dir().join(format!("jwm-candidates-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let first = dir.join("TAKE-old.jpg");
    let later = dir.join("take-new-花.jpg");
    let missing = dir.join("take-new-İ.jpg");
    let other = dir.join("other.jpg");
    std::fs::write(&first, bench::jpeg(true)).unwrap();
    std::fs::write(&later, bench::jpeg(false)).unwrap();
    std::fs::write(&other, bench::jpeg(true)).unwrap();
    let mut paths = vec![first; MAX_ROWS + 1];
    paths.extend([later.clone(), missing.clone(), other]);
    let cache = Cache::new();
    let mut scope = Scope::new(&paths, &cache);
    let initial = run(&mut scope, "name:take camera:orchid");
    assert_eq!(
        (initial.matches, initial.rows.len(), initial.unavailable),
        (MAX_ROWS + 1, MAX_ROWS, 1)
    );
    assert_eq!(
        scope.names.as_ref().unwrap().indices().count(),
        MAX_ROWS + 3
    );
    std::fs::write(&missing, bench::jpeg(false)).unwrap();
    let narrowed = run(&mut scope, "camera:cedar name:take-new");
    assert_eq!((narrowed.matches, narrowed.unavailable), (2, 0));
    assert_eq!(narrowed.rows[0].index, MAX_ROWS + 1);
    assert_eq!(narrowed.rows[1].index, MAX_ROWS + 2);
    assert_eq!(run(&mut scope, "name:take-new name:花").matches, 1);
    assert_eq!(run(&mut scope, "name:take i̇").matches, 1);
    assert_eq!(run(&mut scope, "name:other").matches, 1);
    assert_eq!(run(&mut scope, "orchid").matches, MAX_ROWS + 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn verified_negatives_survive_eviction_but_not_replacement_or_unlink() {
    let dir = std::env::temp_dir().join(format!("jwm-negative-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("alias.jpg");
    let file = dir.join("source.jpg");
    let replacement = dir.join("new.jpg");
    std::fs::write(&file, bench::jpeg(false)).unwrap();
    std::os::unix::fs::symlink(&file, &path).unwrap();
    // Force an eviction on every insertion. A fall-through has to reparse.
    let cache = Cache(Mutex::new(IndexedByteCache::new(0, 0)));
    let paths = [path.clone()];
    let mut scope = Scope::new(&paths, &cache);
    assert_eq!(run(&mut scope, "camera:orchid").matches, 0);
    assert_eq!(run(&mut scope, "camera:orchid").metadata_skipped, 1);
    assert_eq!(run(&mut scope, "name:alias lens:35").matches, 1);
    assert_eq!(run(&mut scope, "alias cedar").matches, 1);
    assert_eq!(run(&mut scope, "camera:35").matches, 0);
    let old = open_image_file(&path).unwrap().1;
    std::fs::write(&replacement, bench::jpeg(true)).unwrap();
    assert_eq!(old.byte_len(), replacement.metadata().unwrap().len());
    std::fs::rename(&replacement, &file).unwrap();
    let hit = run(&mut scope, "camera:orchid");
    assert_eq!((hit.matches, hit.metadata_skipped), (1, 0));
    assert_ne!(hit.rows[0].version, old);
    assert_eq!(run(&mut scope, "camera:cedar").matches, 0);
    std::fs::remove_file(&file).unwrap();
    let absent = run(&mut scope, "camera:cedar");
    assert_eq!(
        (absent.matches, absent.unavailable, absent.metadata_skipped),
        (0, 1, 0)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cancelled_or_overlong_refresh_cannot_resurrect_a_reply() {
    let paths = vec![PathBuf::from("unreadable.jpg")];
    let cache = Cache::new();
    let mut scope = Scope::new(&paths, &cache);
    assert_eq!(run(&mut scope, "name:read").unavailable, 1);
    let cancelled = request("name:readmore");
    cancelled.cancelled.store(true, Ordering::Relaxed);
    scope.scan(&cancelled, |_| panic!("cancelled request published"));
    assert_eq!(scope.names.unwrap().indices().collect::<Vec<_>>(), [0]);

    // Model an old result already in the mailbox, with the same editor
    // revision as a refresh. No scheduling or wall-clock assumption.
    let mut view = PhotoSearch::new(paths.into(), cache, 1, Default::default()).unwrap();
    view.query.text = "q".repeat(MAX_QUERY_CHARS + 1);
    *view.mailbox.reply.lock().unwrap() = Some(SearchResult {
        revision: view.query.revision,
        matches: 3,
        ..SearchResult::default()
    });
    view.refresh();
    assert!(!view.poll());
    assert!(!view.loading());
    assert_eq!(view.matches, 0);
}

#[test]
fn ascii_filter_never_hides_a_projected_basename_match() {
    use std::os::unix::ffi::OsStrExt;
    for raw in [
        b"/parent/path/IMG_2026.JpG".as_slice(),
        b"/nonmatch/name\x7fpart\t2.jpg",
        b"/bad-\xff/UPPER.JPG",
        b"invalid-\xff.png",
        "花/ΟΣ-İ-K.png".as_bytes(),
        b"/",
    ] {
        let path = Path::new(std::ffi::OsStr::from_bytes(raw));
        let display = ui_name(path);
        let folded = folded_name(&display);
        for word in folded.split_whitespace() {
            for (start, _) in word.char_indices() {
                for (end, ch) in word.char_indices().skip_while(|(i, _)| *i < start) {
                    let needle = &word[start..end + ch.len_utf8()];
                    assert!(!ascii_miss(path, needle.as_bytes()), "{path:?} {needle}");
                }
            }
        }
    }
    assert!(ascii_miss(Path::new("other.JPG"), b"orchid"));
    assert!(!ascii_miss(Path::new("other.JPG"), b"jpg"));
}
