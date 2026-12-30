use super::*;
use std::{fs, sync::atomic::AtomicU64};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "jwm-music-query-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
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

fn seed(connection: &mut Connection, tracks: usize) {
    let transaction = connection.transaction().unwrap();
    transaction
        .execute("INSERT INTO roots VALUES(1,'/library')", [])
        .unwrap();
    let mut insert = transaction
        .prepare(
            "INSERT INTO tracks(root_id,path,identity,title,artist,album,duration)
         VALUES(1,?1,'fixture',?2,?3,'Test album',60.0)",
        )
        .unwrap();
    for index in (0..tracks).rev() {
        let title = if index == 3 {
            "catalog catalog special".to_owned()
        } else {
            format!("catalog number {index}")
        };
        insert
            .execute(params![
                format!("/library/track-{index:07}.wav"),
                title,
                format!("artist{:03}", index % 100),
            ])
            .unwrap();
    }
    drop(insert);
    transaction.commit().unwrap();
}

#[test]
fn memo_keeps_exact_rank_path_order_and_never_reuses_an_old_catalog() {
    let fixture = Fixture::new();
    let db = fixture.0.join("catalog.sqlite");
    let mut library = Library::open(&db).unwrap();
    seed(&mut library.connection, 80);
    let terms = "\"catalog\"";
    let first = library.search_sql(terms, 50).unwrap();
    assert_eq!(first.len(), 50);
    assert!(first[0].path.ends_with("0000003.wav"));
    // Deterministically exercise the hit; correctness is independent of the
    // wall-clock admission threshold for this small fixture.
    let revision = library.search_revision().unwrap();
    {
        let mut cache = library.search_cache.borrow_mut();
        cache.at(revision);
        cache.remember(terms.to_owned(), 50, &first);
    }
    assert_eq!(library.search("   catalog ", 50).unwrap(), first);
    assert_eq!(library.search("catalog", 1).unwrap(), first[..1]);

    let mut other = Connection::open(&db).unwrap();
    let tx = other.transaction().unwrap();
    tx.execute("DELETE FROM tracks WHERE path=?1", [&first[0].path])
        .unwrap();
    // Uncommitted external writes are not visible to the reader.
    assert_eq!(library.search("catalog", 50).unwrap(), first);
    tx.commit().unwrap();
    let updated = library.search("catalog", 50).unwrap();
    assert_eq!(updated, library.search_sql(terms, 50).unwrap());
    assert_ne!(updated, first);
    let revision = library.search_revision().unwrap();
    {
        let mut cache = library.search_cache.borrow_mut();
        cache.at(revision);
        cache.remember(terms.to_owned(), 50, &updated);
    }
    library
        .connection
        .execute(
            "UPDATE tracks SET title='removed from search' WHERE path=?1",
            [&updated[0].path],
        )
        .unwrap();
    let updated_again = library.search("catalog", 50).unwrap();
    assert_eq!(updated_again, library.search_sql(terms, 50).unwrap());
    assert_ne!(updated_again, updated);
}

#[test]
fn memo_rejects_large_entries_and_caps_retained_results() {
    let mut cache = SearchCache::default();
    let mut rows = vec![Track {
        path: "/library/a".to_owned(),
        title: String::new(),
        artist: String::new(),
        album: String::new(),
        duration_seconds: None,
    }];
    for i in 0..10 {
        cache.remember(format!("{i}"), 1, &rows);
    }
    assert_eq!(cache.rows.len(), SEARCH_CACHE_SLOTS);
    assert_eq!(cache.rows.back().unwrap().0, "6");
    rows[0].title = "a".repeat(SEARCH_CACHE_ENTRY_BYTES);
    cache.remember("too large".into(), 1, &rows);
    assert_eq!(cache.rows.len(), SEARCH_CACHE_SLOTS);
    assert_eq!(cache.rows.front().unwrap().0, "9");
}

#[test]
#[ignore = "paired search performance on a disposable 100,000-track SQLite fixture"]
fn compare_ranked_search_paths() {
    let fixture = Fixture::new();
    let db = fixture.0.join("catalog.sqlite");
    let mut library = Library::open(&db).unwrap();
    seed(&mut library.connection, 100_000);
    let terms = "\"catalog\"";
    let reference = library.search_sql(terms, 50).unwrap();
    assert_eq!(reference.len(), 50);
    let mut direct = Vec::new();
    let mut cold_memo = Vec::new();
    let mut hot_memo = Vec::new();
    for i in 0..24 {
        let plain = || {
            let start = Instant::now();
            let rows = library.search_sql(terms, 50).unwrap();
            let elapsed = start.elapsed();
            assert_eq!(rows, reference);
            elapsed
        };
        let memo = || {
            library.search_cache.borrow_mut().rows.clear();
            let start = Instant::now();
            let rows = library.search("catalog", 50).unwrap();
            let miss = start.elapsed();
            assert_eq!(rows, reference);
            assert_eq!(library.search_cache.borrow().rows.len(), 1);
            let start = Instant::now();
            let rows = library.search("catalog", 50).unwrap();
            let hit = start.elapsed();
            assert_eq!(rows, reference);
            (miss, hit)
        };
        let (baseline, (miss, hit)) = if i % 2 == 0 {
            (plain(), memo())
        } else {
            let outcome = memo();
            (plain(), outcome)
        };
        if i >= 4 {
            direct.push(baseline.as_secs_f64() * 1000.);
            cold_memo.push(miss.as_secs_f64() * 1000.);
            hot_memo.push(hit.as_secs_f64() * 1000.);
        }
    }
    for (name, mut samples) in [
        ("direct", direct),
        ("memo_miss", cold_memo),
        ("memo_hit", hot_memo),
    ] {
        samples.sort_by(f64::total_cmp);
        eprintln!(
            "{name} P50 {:.6}ms / P95 {:.6}ms, raw {samples:?}",
            samples[9], samples[18]
        );
    }
}

#[test]
fn superseded_vm_query_stops_and_next_generation_reuses_the_connection() {
    let fixture = Fixture::new();
    let mut library = Library::open(&fixture.0.join("catalog.sqlite")).unwrap();
    seed(&mut library.connection, 5_000);
    let expected = library.search_sql("\"special\"", 50).unwrap();
    assert_eq!(expected.len(), 1);
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    // Entry is call 1. The next checks occur in SQLite while the broad
    // statement is executing, not on a second thread with a sleep race.
    let result = library
        .search_while_current("catalog", 50, move || {
            observed.fetch_add(1, Ordering::Relaxed) < 2
        })
        .unwrap();
    assert!(result.is_none());
    assert!(calls.load(Ordering::Relaxed) >= 3);
    assert!(library.search_cache.borrow().rows.is_empty());
    assert_eq!(library.search("special", 50).unwrap(), expected);
    assert_eq!(
        library
            .search_while_current("special", 50, || true)
            .unwrap(),
        Some(expected)
    );
    assert!(
        library
            .search_while_current("catalog", 50, || false)
            .unwrap()
            .is_none()
    );
    assert!(
        library
            .search_while_current(&"a".repeat(MAX_QUERY + 1), 50, || true)
            .is_err()
    );
    // Both an interrupt and a real error must leave the hook cleared.
    assert_eq!(library.search("catalog", 50).unwrap().len(), 50);
}

#[test]
#[ignore = "paired supersession latency on a disposable 100,000-track SQLite fixture"]
fn compare_superseded_query_latency() {
    let fixture = Fixture::new();
    let mut library = Library::open(&fixture.0.join("catalog.sqlite")).unwrap();
    seed(&mut library.connection, 100_000);
    let old = library.search_sql("\"catalog\"", 50).unwrap();
    let expected = library.search_sql("\"special\"", 50).unwrap();
    assert_eq!(old.len(), 50);
    assert_eq!(expected.len(), 1);
    let mut baseline = Vec::new();
    let mut candidate = Vec::new();
    let mut sample = |cancel: bool| {
        library.search_cache.borrow_mut().rows.clear();
        let witness = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let started = Arc::clone(&witness);
        let calls = AtomicU64::new(if cancel { 0 } else { 1 });
        let current = move || {
            let n = calls.fetch_add(1, Ordering::Relaxed);
            if n == 2 {
                *started.lock().unwrap() = Some(Instant::now());
            }
            n < 2
        };
        if cancel {
            assert!(
                library
                    .search_while_current("catalog", 50, current)
                    .unwrap()
                    .is_none()
            );
        } else {
            // Same supersession checkpoint, but let the obsolete statement
            // finish as the previous query worker did.
            library
                .connection
                .progress_handler(
                    1000,
                    Some(move || {
                        current();
                        false
                    }),
                )
                .unwrap();
            let obsolete = library.search("catalog", 50);
            library
                .connection
                .progress_handler(0, None::<fn() -> bool>)
                .unwrap();
            assert_eq!(obsolete.unwrap(), old);
        }
        let start = witness.lock().unwrap().expect("supersession during SQL");
        let rows = if cancel {
            library
                .search_while_current("special", 50, || true)
                .unwrap()
                .unwrap()
        } else {
            library.search("special", 50).unwrap()
        };
        let elapsed = start.elapsed();
        assert_eq!(rows, expected);
        elapsed.as_secs_f64() * 1000.
    };
    for i in 0..44 {
        let (a, b) = if i % 2 == 0 {
            (sample(false), sample(true))
        } else {
            let b = sample(true);
            (sample(false), b)
        };
        if i >= 4 {
            baseline.push(a);
            candidate.push(b);
        }
    }
    let mut unchanged_baseline = Vec::new();
    let mut unchanged_candidate = Vec::new();
    let mut baseline_control_a = Vec::new();
    let mut baseline_control_b = Vec::new();
    let mut control = |with_hook: bool| {
        library.search_cache.borrow_mut().rows.clear();
        let start = Instant::now();
        let rows = if with_hook {
            library
                .search_while_current("catalog", 50, || true)
                .unwrap()
                .unwrap()
        } else {
            library.search("catalog", 50).unwrap()
        };
        let elapsed = start.elapsed();
        assert_eq!(rows, old);
        elapsed.as_secs_f64() * 1000.
    };
    for i in 0..44 {
        // Interleave identical A/A controls to show local tail noise rather
        // than attributing every scheduler outlier to the progress hook.
        let (a, b, c, d) = if i % 2 == 0 {
            (
                control(false),
                control(true),
                control(false),
                control(false),
            )
        } else {
            let d = control(false);
            let c = control(false);
            let b = control(true);
            (control(false), b, c, d)
        };
        if i >= 4 {
            unchanged_baseline.push(a);
            unchanged_candidate.push(b);
            baseline_control_a.push(c);
            baseline_control_b.push(d);
        }
    }
    let paired_ratio = |before: &[f64], after: &[f64]| {
        let mut ratios = before
            .iter()
            .zip(after)
            .map(|(a, b)| b / a)
            .collect::<Vec<_>>();
        ratios.sort_by(f64::total_cmp);
        ratios[19]
    };
    eprintln!(
        "current paired median ratio {:.6}; A/A paired median ratio {:.6}",
        paired_ratio(&unchanged_baseline, &unchanged_candidate),
        paired_ratio(&baseline_control_a, &baseline_control_b)
    );

    for (name, mut samples) in [
        ("obsolete-finishes", baseline),
        ("obsolete-cancelled", candidate),
        ("current-unhooked", unchanged_baseline),
        ("current-hooked", unchanged_candidate),
        ("A/A-first", baseline_control_a),
        ("A/A-second", baseline_control_b),
    ] {
        samples.sort_by(f64::total_cmp);
        eprintln!(
            "{name} P50 {:.6}ms / P95 {:.6}ms, raw {samples:?}",
            samples[19], samples[37]
        );
    }
}

fn queue_index_present(c: &Connection) -> bool {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index' AND name='queue_items_by_track')",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn root_removal_indexes_only_at_publication_and_preserves_other_queue() {
    let fixture = Fixture::new();
    let path = fixture.0.join("catalog.sqlite");
    let library = Library::open(&path).unwrap();
    assert!(queue_index_present(&library.connection));
    library
        .connection
        .execute_batch(
            "DROP INDEX queue_items_by_track;
         INSERT INTO roots VALUES(1,'/jwm-fixture-removed'),(2,'/jwm-fixture-retained');
         INSERT INTO tracks VALUES(1,1,'/remove.wav','a','Removed','artist','album',60),
             (2,2,'/keep.wav','b','Retained','artist','album',60);
         INSERT INTO queue_items(track_id,identity) VALUES(2,'b'),(1,'a'),(2,'b'),(1,'a');
         UPDATE queue_state SET cursor=2;
         INSERT INTO queue_playback(singleton,queue_id,position_us,state,session_epoch)
             SELECT 1,2,1400000,'Paused',epoch FROM queue_session;",
        )
        .unwrap();
    let old_epoch: i64 = library
        .connection
        .query_row("SELECT epoch FROM queue_session", [], |r| r.get(0))
        .unwrap();
    drop(library);
    let mut library = Library::open(&path).unwrap();
    assert!(!queue_index_present(&library.connection));
    assert!(
        !library
            .remove_root(Path::new("/jwm-fixture-absent"))
            .unwrap()
    );
    assert!(!queue_index_present(&library.connection));
    assert!(
        library
            .remove_root(Path::new("/jwm-fixture-removed"))
            .unwrap()
    );
    assert!(queue_index_present(&library.connection));
    let rows = library.queue().unwrap();
    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![1, 3]);
    assert!(
        rows.iter()
            .all(|r| r.path == "/keep.wav" && r.unchanged && !r.current)
    );
    let state: (Option<i64>,i64,i64) = library.connection.query_row(
        "SELECT cursor,epoch,(SELECT count(*) FROM queue_playback) FROM queue_state CROSS JOIN queue_session", [],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(state, (None, old_epoch + 1, 0));
    assert!(library.search("Removed", 50).unwrap().is_empty());
    assert_eq!(library.search("Retained", 50).unwrap().len(), 1);
    library
        .connection
        .execute(
            "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
            [],
        )
        .unwrap();
}

#[test]
fn queue_index_rejects_oversized_upgrade_and_rolls_back_with_delete() {
    let fixture = Fixture::new();
    let mut lib = Library::open(&fixture.0.join("catalog.sqlite")).unwrap();
    seed(&mut lib.connection, 4);
    lib.connection
        .execute_batch(
            "DROP INDEX queue_items_by_track;
         WITH RECURSIVE i(n) AS(VALUES(1) UNION ALL SELECT n+1 FROM i WHERE n<513)
         INSERT INTO queue_items(track_id,identity) SELECT 1,'fixture' FROM i;",
        )
        .unwrap();
    ensure_queue_track_index(&lib.connection).unwrap();
    assert!(!queue_index_present(&lib.connection));
    lib.connection
        .execute("DELETE FROM queue_items WHERE id=513", [])
        .unwrap();
    let tx = lib
        .connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    ensure_queue_track_index(&tx).unwrap();
    assert!(queue_index_present(&tx));
    tx.execute("DELETE FROM roots WHERE id=1", []).unwrap();
    assert_eq!(
        tx.query_row("SELECT count(*) FROM queue_items", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    tx.rollback().unwrap();
    assert!(!queue_index_present(&lib.connection));
    assert_eq!(
        lib.connection
            .query_row("SELECT count(*) FROM queue_items", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        512
    );
    assert_eq!(lib.search("catalog", 50).unwrap().len(), 4);
}

#[test]
fn scan_removal_upgrades_legacy_queue_index_and_keeps_live_other_track() {
    let fixture = Fixture::new();
    let root = fixture.0.join("music");
    fs::create_dir(&root).unwrap();
    let keep = root.join("keep.wav");
    let remove = root.join("remove.wav");
    fs::write(&keep, b"keep").unwrap();
    fs::write(&remove, b"remove").unwrap();
    let mut lib = Library::open(&fixture.0.join("catalog.sqlite")).unwrap();
    lib.add_root(&root).unwrap();
    let extract = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
        Ok(Track {
            path: path.to_str().unwrap().to_owned(),
            title: path.file_stem().unwrap().to_str().unwrap().to_owned(),
            artist: "artist".into(),
            album: "album".into(),
            duration_seconds: Some(60.),
        })
    };
    let cancelled = AtomicBool::new(false);
    assert_eq!(
        lib.scan_with_probe(&root, &cancelled, || Ok(()), extract)
            .unwrap()
            .indexed,
        2
    );
    let removed = lib.enqueue(&remove).unwrap();
    let current = lib.enqueue(&keep).unwrap();
    let source = lib.open_queued_session(Some(current)).unwrap();
    let playback = QueuePlayback {
        queue_id: current,
        session_epoch: source.session_epoch,
        position_us: 1400000,
        state: "Paused".into(),
    };
    assert!(lib.save_queue_playback(&playback).unwrap());
    lib.connection
        .execute_batch("DROP INDEX queue_items_by_track")
        .unwrap();
    assert_eq!(
        lib.scan_with_probe(&root, &cancelled, || Ok(()), extract)
            .unwrap()
            .unchanged,
        2
    );
    assert!(!queue_index_present(&lib.connection));
    let other = Library::open(&fixture.0.join("catalog.sqlite")).unwrap();
    let revision = other.search_revision().unwrap();
    assert!(lib.try_save_queue_playback(&playback).unwrap());
    assert_eq!(other.search_revision().unwrap(), revision);
    other.connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    let error = lib.try_save_queue_playback(&playback).unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code),
        Some(rusqlite::ErrorCode::DatabaseBusy)
    );
    other.connection.execute_batch("ROLLBACK").unwrap();
    let budget: i64 = lib
        .connection
        .pragma_query_value(None, "busy_timeout", |r| r.get(0))
        .unwrap();
    assert_eq!(budget, 5000);
    let custom = Duration::from_millis(731);
    lib.connection.busy_timeout(custom).unwrap();
    assert!(lib.try_save_queue_playback(&playback).unwrap());
    assert_eq!(busy_budget(&lib.connection).unwrap(), custom);
    assert_eq!(other.search_revision().unwrap(), revision);
    // A tag replacement covers a prior path and cannot need a delete.
    fs::write(&remove, b"new identity").unwrap();
    let result = lib
        .scan_with_probe(&root, &cancelled, || Ok(()), extract)
        .unwrap();
    assert_eq!(
        (result.unchanged, result.indexed, result.removed),
        (1, 1, 0)
    );
    assert!(!queue_index_present(&lib.connection));
    assert!(!lib.queue().unwrap()[0].unchanged);
    fs::remove_file(&remove).unwrap();
    let result = lib
        .scan_with_probe(&root, &cancelled, || Ok(()), extract)
        .unwrap();
    assert_eq!((result.unchanged, result.removed), (1, 1));
    assert!(queue_index_present(&lib.connection));
    let rows = lib.queue().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, current);
    assert!(rows[0].current && rows[0].unchanged && current != removed);
    let checkpoint: (i64, i64, String, i64) = lib
        .connection
        .query_row(
            "SELECT queue_id,position_us,state,session_epoch FROM queue_playback",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        checkpoint,
        (current, 1400000, "Paused".into(), source.session_epoch)
    );
    assert!(lib.save_queue_playback(&playback).unwrap());
    assert!(lib.search("remove", 50).unwrap().is_empty());
}

#[test]
fn near_empty_removal_keeps_wal_reader_and_rolls_back_trigger_on_abort() {
    let fixture = Fixture::new();
    let path = fixture.0.join("catalog.sqlite");
    let mut library = Library::open(&path).unwrap();
    seed(&mut library.connection, 8192);
    library
        .connection
        .execute_batch(
            "INSERT INTO roots VALUES(2,'/other');
             INSERT INTO tracks VALUES(9000,2,'/other/a.wav','kept','Kept','a','b',1);
             INSERT INTO queue_items(track_id,identity) VALUES(9000,'kept'),(1,'fixture'),(9000,'kept');
             UPDATE queue_state SET cursor=2;
             INSERT INTO queue_playback VALUES(1,2,1400000,'Paused',1);
             UPDATE queue_session SET epoch=9223372036854775807;
             UPDATE queue_playback SET session_epoch=9223372036854775807;",
        )
        .unwrap();
    let eligible = |db: &mut Connection| {
        let tx = db.transaction().unwrap();
        rebuild_after_removal(&tx, 1).unwrap()
    };
    assert!(eligible(&mut library.connection));
    let root = Path::new("/library");
    // The real cursor trigger aborts after DROP TRIGGER in this transaction.
    assert!(library.remove_root(root).is_err());
    assert!(eligible(&mut library.connection));
    assert_eq!(library.queue().unwrap().len(), 3);
    assert!(library.queue().unwrap()[1].current);
    assert_eq!(library.search("special", 1).unwrap().len(), 1);
    let saved: (i64, i64) = library
        .connection
        .query_row("SELECT queue_id,position_us FROM queue_playback", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(saved, (2, 1400000));
    library
        .connection
        .execute_batch(
            "UPDATE queue_session SET epoch=1;
             UPDATE queue_playback SET session_epoch=1;
             CREATE TRIGGER custom AFTER DELETE ON tracks BEGIN SELECT 1; END;",
        )
        .unwrap();
    assert!(!eligible(&mut library.connection));
    library
        .connection
        .execute_batch("DROP TRIGGER custom")
        .unwrap();

    let reader = Library::open(&path).unwrap();
    let snapshot = reader.connection.unchecked_transaction().unwrap();
    let before = reader.search("special", 1).unwrap();
    assert_eq!(before.len(), 1);
    assert!(library.remove_root(root).unwrap());
    assert_eq!(reader.search("special", 1).unwrap(), before);
    snapshot.commit().unwrap();
    assert!(reader.search("special", 1).unwrap().is_empty());
    assert_eq!(reader.search("kept", 1).unwrap().len(), 1);
    let ids: Vec<_> = reader.queue().unwrap().iter().map(|row| row.id).collect();
    assert_eq!(ids, [1, 3]);
    assert!(reader.restore_queue_playback().unwrap().is_none());
    let state: (Option<i64>, i64) = reader
        .connection
        .query_row(
            "SELECT cursor,epoch FROM queue_state CROSS JOIN queue_session",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, (None, 2));
    // A subsequent ordinary removal must use the restored trigger.
    assert!(library.remove_root(Path::new("/other")).unwrap());
    assert!(reader.search("kept", 1).unwrap().is_empty());
    library
        .connection
        .execute_batch("INSERT INTO search(search,rank) VALUES('integrity-check',1)")
        .unwrap();
}

#[test]
fn cancelled_scan_writer_restores_budget_and_leaves_connection_reusable() {
    let fixture = Fixture::new();
    let path = fixture.0.join("catalog.sqlite");
    let library = Library::open(&path).unwrap();
    let other = Library::open(&path).unwrap();
    other.connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    let cancelled = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(60));
            cancelled.store(true, Ordering::Relaxed);
        });
        let result = begin_scan_write(&library.connection, &cancelled);
        assert_eq!(result.err().unwrap().to_string(), "Music scan cancelled");
    });
    let budget: i64 = library
        .connection
        .pragma_query_value(None, "busy_timeout", |r| r.get(0))
        .unwrap();
    assert_eq!(budget, 5000);
    other.connection.execute_batch("ROLLBACK").unwrap();
    begin_scan_write(&library.connection, &AtomicBool::new(false))
        .unwrap()
        .commit()
        .unwrap();
}

#[test]
#[ignore = "paired actual catalog removal on disposable SQLite databases"]
fn compare_queue_cascade_index() {
    compare_root_removals(false);
}

#[test]
#[ignore = "paired indexed cascade vs bounded FTS rebuild on disposable WAL copies"]
fn compare_indexed_root_fts() {
    compare_root_removals(true);
}

fn compare_root_removals(fts: bool) {
    for (count, queued, retain_all) in [
        (1000, 512, false),
        (10000, 512, false),
        (50000, 512, false),
        (10000, 512, true),
        (50000, 512, true),
        (50000, 0, false),
    ] {
        let fixture = Fixture::new();
        let source = fixture.0.join("source.sqlite");
        let mut lib = Library::open(&source).unwrap();
        seed(&mut lib.connection, count);
        lib.connection
            .execute_batch(
                "DROP INDEX queue_items_by_track;
             INSERT INTO roots VALUES(2,'/retained');
             INSERT INTO tracks(root_id,path,identity,title,artist,album,duration)
             VALUES(2,'/retained/keep.wav','kept','Kept','artist','album',60);",
            )
            .unwrap();
        for i in 0..queued {
            let track = if retain_all || i % 32 == 0 {
                count as i64 + 1
            } else {
                (i * count / queued) as i64 + 1
            };
            lib.connection.execute("INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE id=?1",[track]).unwrap();
        }
        if queued > 0 {
            lib.connection.execute_batch("UPDATE queue_state SET cursor=2;
                INSERT INTO queue_playback(singleton,queue_id,position_us,state,session_epoch) SELECT 1,2,1400000,'Paused',epoch FROM queue_session;").unwrap();
        }
        if fts {
            lib.connection
                .execute_batch("CREATE INDEX queue_items_by_track ON queue_items(track_id)")
                .unwrap();
        }
        let expected_ids: Vec<i64> = lib
            .queue()
            .unwrap()
            .iter()
            .filter(|r| r.path == "/retained/keep.wav")
            .map(|r| r.id)
            .collect();
        assert_eq!(
            expected_ids.len(),
            if retain_all {
                512
            } else if queued > 0 {
                16
            } else {
                0
            }
        );
        let epoch: i64 = lib
            .connection
            .query_row("SELECT epoch FROM queue_session", [], |r| r.get(0))
            .unwrap();
        lib.connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(lib);
        for control in [false, true] {
            for trial in 0..10 {
                let arm = |candidate: bool| {
                    let file = fixture.0.join("arm.sqlite");
                    fs::copy(&source, &file).unwrap();
                    let mut lib = Library::open(&file).unwrap();
                    assert_eq!(queue_index_present(&lib.connection), fts);
                    let start = Instant::now();
                    if fts {
                        let root = Path::new("/library");
                        let removed = if candidate && !control {
                            lib.remove_root(root)
                        } else {
                            lib.remove_root_inner(root, false)
                        };
                        assert!(removed.unwrap());
                    } else if candidate && !control {
                        // Isolate the original FK index comparison even
                        // after adding a separate FTS rebuild strategy.
                        assert!(lib.remove_root_inner(Path::new("/library"), false).unwrap());
                    } else {
                        assert_eq!(
                            lib.connection
                                .execute("DELETE FROM roots WHERE path=?1", ["/library"])
                                .unwrap(),
                            1
                        );
                    }
                    let ms = start.elapsed().as_secs_f64() * 1000.;
                    assert_eq!(
                        queue_index_present(&lib.connection),
                        fts || (candidate && !control && queued > 0)
                    );
                    let rows = lib.queue().unwrap();
                    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), expected_ids);
                    assert!(rows.iter().all(|r| r.path == "/retained/keep.wav"
                        && r.unchanged
                        && r.current == (retain_all && r.id == 2)));
                    let state:(Option<i64>,i64,i64)=lib.connection.query_row(
                        "SELECT cursor,epoch,(SELECT count(*) FROM queue_playback) FROM queue_state CROSS JOIN queue_session",[],
                        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
                    assert_eq!(
                        state,
                        if retain_all {
                            (Some(2), epoch, 1)
                        } else {
                            (None, epoch + i64::from(queued > 0), 0)
                        }
                    );
                    if retain_all {
                        let checkpoint:(i64,i64,String,i64)=lib.connection.query_row(
                            "SELECT queue_id,position_us,state,session_epoch FROM queue_playback",[],
                            |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
                        assert_eq!(checkpoint, (2, 1400000, "Paused".into(), epoch));
                    }
                    assert!(lib.search("catalog", 50).unwrap().is_empty());
                    assert_eq!(
                        lib.search("", 50)
                            .unwrap()
                            .iter()
                            .map(|r| r.path.as_str())
                            .collect::<Vec<_>>(),
                        vec!["/retained/keep.wav"]
                    );
                    lib.connection
                        .execute(
                            "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                            [],
                        )
                        .unwrap();
                    let fk_errors: i64 = lib
                        .connection
                        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                            r.get(0)
                        })
                        .unwrap();
                    assert_eq!(fk_errors, 0);
                    drop(lib);
                    fs::remove_file(file).unwrap();
                    ms
                };
                let (a, b) = if trial % 2 == 0 {
                    (arm(false), arm(true))
                } else {
                    let b = arm(true);
                    (arm(false), b)
                };
                let tag = if fts { "FTS" } else { "CASCADE" };
                println!("{tag},{count},{queued},{retain_all},{control},{trial},{a:.6},{b:.6}");
            }
        }
    }
}

#[test]
#[ignore = "paired scan publication and actual queue writer on disposable WAL databases"]
fn compare_scan_delete_queue_writer() {
    // The fixture begins at the publication boundary, after a scan has
    // staged its private snapshot. It is not a directory traversal benchmark.
    for (count, retain_all) in [
        (10_000, false),
        (10_000, true),
        (50_000, false),
        (50_000, true),
    ] {
        let fixture = Fixture::new();
        let source = fixture.0.join("source.sqlite");
        let keep = fixture.0.join("keep.wav");
        fs::write(&keep, b"retained audio fixture").unwrap();
        let keep_identity = identity(&fs::metadata(&keep).unwrap());
        let keep_text = keep.to_str().unwrap();
        let mut lib = Library::open(&source).unwrap();
        seed(&mut lib.connection, count);
        lib.connection
            .execute_batch(
                "DROP INDEX queue_items_by_track; INSERT INTO roots VALUES(2,'/retained');",
            )
            .unwrap();
        lib.connection.execute("INSERT INTO tracks(root_id,path,identity,title,artist,album,duration) VALUES(2,?1,?2,'Kept','artist','album',60)", params![keep_text, keep_identity]).unwrap();
        for i in 0..511 {
            let track = if retain_all || i % 32 == 0 {
                count as i64 + 1
            } else {
                (i * count / 511) as i64 + 1
            };
            lib.connection.execute("INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE id=?1", [track]).unwrap();
        }
        let current = lib.open_queued_session(Some(1)).unwrap();
        let epoch = current.session_epoch;
        let playback = QueuePlayback {
            queue_id: 1,
            session_epoch: epoch,
            position_us: 1400000,
            state: "Paused".into(),
        };
        assert!(lib.save_queue_playback(&playback).unwrap());
        let expected_ids: Vec<_> = lib
            .queue()
            .unwrap()
            .iter()
            .filter(|r| r.path == keep_text)
            .map(|r| r.id)
            .collect();
        assert_eq!(expected_ids.len(), if retain_all { 511 } else { 16 });
        lib.connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(lib);
        for control in [false, true] {
            for trial in 0..8 {
                let arm = |candidate: bool| {
                    let file = fixture.0.join("arm.sqlite");
                    fs::copy(&source, &file).unwrap();
                    let mut scanner = Library::open(&file).unwrap();
                    let mut foreground = Library::open(&file).unwrap();
                    let mut witness = Connection::open(&file).unwrap();
                    witness.busy_timeout(Duration::ZERO).unwrap();
                    assert!(!queue_index_present(&scanner.connection));
                    scanner.connection.execute_batch("CREATE TEMP TABLE scan_prior(path TEXT PRIMARY KEY, identity TEXT NOT NULL) WITHOUT ROWID;
                        CREATE TEMP TABLE scan_seen(path TEXT PRIMARY KEY, identity TEXT NOT NULL,title TEXT,artist TEXT,album TEXT,duration REAL);
                        INSERT INTO scan_prior SELECT path,identity FROM tracks WHERE root_id=1;").unwrap();
                    let tx = scanner
                        .connection
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .unwrap();
                    // Independent connection verifies the lock is already held.
                    let error = witness
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .unwrap_err();
                    assert_eq!(
                        error.sqlite_error_code(),
                        Some(rusqlite::ErrorCode::DatabaseBusy)
                    );
                    drop(witness);
                    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(0);
                    let (publication_ms, writer_ms, id) = std::thread::scope(|scope| {
                        let keep = &keep;
                        let worker = scope.spawn(move || {
                            let start = Instant::now();
                            ready_tx.send(start).unwrap();
                            let id = foreground.enqueue(keep).unwrap();
                            (start, Instant::now(), id)
                        });
                        let writer_start = ready_rx.recv().unwrap();
                        let publication_start = Instant::now();
                        assert!(!scan_catalog_changed(&tx, 1).unwrap());
                        if candidate && !control {
                            ensure_queue_track_index(&tx).unwrap();
                        }
                        assert_eq!(tx.execute("DELETE FROM tracks WHERE root_id=?1 AND path NOT IN (SELECT path FROM scan_seen)", [1]).unwrap(), count);
                        // A writer may finish after SQLite releases the lock
                        // but before the scanner thread records its return.
                        // Compare against entry to commit, not its return.
                        let commit_started = Instant::now();
                        tx.commit().unwrap();
                        let published = Instant::now();
                        let (start, end, id) = worker.join().unwrap();
                        assert_eq!(writer_start, start);
                        assert!(start <= publication_start && end >= commit_started);
                        (
                            published.duration_since(publication_start).as_secs_f64() * 1000.,
                            end.duration_since(start).as_secs_f64() * 1000.,
                            id,
                        )
                    });
                    assert_eq!(id, 512);
                    assert_eq!(
                        queue_index_present(&scanner.connection),
                        candidate && !control
                    );
                    let rows = scanner.queue().unwrap();
                    let mut ids = expected_ids.clone();
                    ids.push(512);
                    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), ids);
                    assert!(
                        rows.iter().all(|r| r.path == keep_text
                            && r.unchanged
                            && r.current == (r.id == 1))
                    );
                    let (checkpoint, path, _) = scanner.restore_queue_playback().unwrap().unwrap();
                    assert_eq!(
                        (
                            checkpoint.queue_id,
                            checkpoint.session_epoch,
                            checkpoint.position_us,
                            checkpoint.state,
                            path
                        ),
                        (1, epoch, 1400000, "Paused".into(), keep.clone())
                    );
                    assert!(scanner.search("catalog", 50).unwrap().is_empty());
                    assert_eq!(scanner.search("", 50).unwrap().len(), 1);
                    scanner
                        .connection
                        .execute(
                            "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                            [],
                        )
                        .unwrap();
                    assert_eq!(
                        scanner
                            .connection
                            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
                                .get::<_, i64>(
                                0
                            ))
                            .unwrap(),
                        0
                    );
                    assert_eq!(fs::read(&keep).unwrap(), b"retained audio fixture");
                    drop(scanner);
                    fs::remove_file(file).unwrap();
                    (publication_ms, writer_ms)
                };
                let (a, b) = if trial % 2 == 0 {
                    (arm(false), arm(true))
                } else {
                    let b = arm(true);
                    (arm(false), b)
                };
                println!(
                    "WRITER,{count},{retain_all},{control},{trial},{:.6},{:.6},{:.6},{:.6}",
                    a.0, b.0, a.1, b.1
                );
            }
        }
    }
}

// Cancel from SQLite's update hook on the first actual deleted track.
// This is a deterministic statement-level witness, not a timing race.
fn cancellable_delete_arm(count: usize, candidate: bool) -> (usize, f64, f64) {
    use rusqlite::hooks::Action;
    use std::sync::atomic::AtomicUsize;
    let fixture = Fixture::new();
    let root = fixture.0.join("missing-tracks");
    fs::create_dir(&root).unwrap();
    let other_root = fixture.0.join("retained");
    fs::create_dir(&other_root).unwrap();
    let keep = other_root.join("keep.wav");
    fs::write(&keep, b"retained file").unwrap();
    let db = fixture.0.join("catalog.sqlite");
    let mut scanner = Library::open(&db).unwrap();
    scanner.add_root(&root).unwrap();
    scanner.add_root(&other_root).unwrap();
    scanner.connection.execute(
        "WITH RECURSIVE i(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM i WHERE n<?1)
         INSERT INTO tracks(id,root_id,path,identity,title,artist,album,duration)
         SELECT n,1,printf('%s/track-%07d.wav',?2,n),'missing','Removed song','artist','album',60 FROM i",
        params![count as i64, root.to_str().unwrap()],
    ).unwrap();
    scanner.connection.execute("INSERT INTO tracks(root_id,path,identity,title,artist,album,duration) VALUES(2,?1,?2,'Kept','artist','album',60)",
        params![keep.to_str().unwrap(),identity(&fs::metadata(&keep).unwrap())]).unwrap();
    let current_id = scanner.enqueue(&keep).unwrap();
    let source = scanner.open_queued_session(Some(current_id)).unwrap();
    let checkpoint = QueuePlayback {
        queue_id: current_id,
        session_epoch: source.session_epoch,
        position_us: 1400000,
        state: "Paused".into(),
    };
    assert!(scanner.save_queue_playback(&checkpoint).unwrap());
    scanner
        .connection
        .execute_batch(
            "DROP INDEX queue_items_by_track;
        INSERT INTO queue_items(track_id,identity) VALUES(1,'missing');
        PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    let before = scanner.queue().unwrap();
    let expected: Vec<_> = before
        .iter()
        .map(|r| (r.id, r.path.clone(), r.unchanged, r.current))
        .collect();
    let cancelled = Arc::new(AtomicBool::new(false));
    let deleted = Arc::new(AtomicUsize::new(0));
    let first = Arc::new(std::sync::Mutex::new(None));
    let (flag, observed, first_delete) = (
        Arc::clone(&cancelled),
        Arc::clone(&deleted),
        Arc::clone(&first),
    );
    scanner
        .connection
        .update_hook(Some(move |action: Action, _: &str, table: &str, _: i64| {
            if action == Action::SQLITE_DELETE
                && table == "tracks"
                && observed.fetch_add(1, Ordering::Relaxed) == 0
            {
                *first_delete.lock().unwrap() = Some(Instant::now());
                flag.store(true, Ordering::Relaxed);
            }
        }))
        .unwrap();
    let start = Instant::now();
    let result = if candidate {
        scanner.scan_cancellable(&root, Arc::clone(&cancelled))
    } else {
        scanner.scan(&root, &cancelled)
    };
    let end = Instant::now();
    let elapsed = end.duration_since(start).as_secs_f64() * 1000.;
    let cancellation_ms = end
        .duration_since(first.lock().unwrap().unwrap())
        .as_secs_f64()
        * 1000.;
    assert_eq!(result.unwrap_err().to_string(), "Music scan cancelled");
    assert!(scanner.connection.is_autocommit());
    scanner
        .connection
        .update_hook(None::<fn(Action, &str, &str, i64)>)
        .unwrap();
    let observed = deleted.load(Ordering::Relaxed);
    assert!(observed > 0);
    if candidate {
        assert!(observed < count, "statement must stop before full deletion");
    } else {
        assert_eq!(observed, count);
    }
    // The second connection must acquire the lock with no wait, see the
    // original catalog and exact queue/checkpoint, and be able to write.
    let mut foreground = Library::open(&db).unwrap();
    foreground.connection.busy_timeout(Duration::ZERO).unwrap();
    assert_eq!(
        foreground
            .connection
            .query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        count as i64 + 1
    );
    assert!(!queue_index_present(&foreground.connection));
    assert_eq!(
        foreground
            .queue()
            .unwrap()
            .into_iter()
            .map(|r| (r.id, r.path, r.unchanged, r.current))
            .collect::<Vec<_>>(),
        expected
    );
    let (saved, path, _) = foreground.restore_queue_playback().unwrap().unwrap();
    assert_eq!(
        (
            saved.queue_id,
            saved.session_epoch,
            saved.position_us,
            saved.state,
            path
        ),
        (
            current_id,
            checkpoint.session_epoch,
            1400000,
            "Paused".into(),
            keep.clone()
        )
    );
    assert!(foreground.save_queue_playback(&checkpoint).unwrap());
    assert_eq!(foreground.search("Removed", 50).unwrap().len(), 50);
    foreground
        .connection
        .execute(
            "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
            [],
        )
        .unwrap();
    assert_eq!(
        foreground
            .connection
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
        0
    );
    // Deliberately leave old flag true; a subsequent ordinary query on
    // the same scanner must not be interrupted by the retired callback.
    assert_eq!(
        scanner
            .connection
            .query_row("SELECT sum(id) FROM tracks", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        ((count + 1) * (count + 2) / 2) as i64
    );
    cancelled.store(false, Ordering::Relaxed);
    let summary = scanner
        .scan_cancellable(&root, Arc::clone(&cancelled))
        .unwrap();
    assert_eq!(summary.removed, count);
    assert!(queue_index_present(&scanner.connection));
    assert!(scanner.search("Removed", 50).unwrap().is_empty());
    let rows = scanner.queue().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, current_id);
    assert!(rows[0].current && rows[0].unchanged);
    assert!(scanner.save_queue_playback(&checkpoint).unwrap());
    assert_eq!(fs::read(&keep).unwrap(), b"retained file");
    (observed, elapsed, cancellation_ms)
}

#[test]
fn scan_cancellation_interrupts_deletion_and_clears_hook() {
    cancellable_delete_arm(10_000, true);
}

#[test]
#[ignore = "paired cancellation latency from first SQLite track deletion"]
fn compare_scan_cancellation_latency() {
    for count in [10_000, 50_000] {
        for control in [false, true] {
            for trial in 0..8 {
                let (a, b) = if trial % 2 == 0 {
                    (
                        cancellable_delete_arm(count, false),
                        cancellable_delete_arm(count, !control),
                    )
                } else {
                    let b = cancellable_delete_arm(count, !control);
                    (cancellable_delete_arm(count, false), b)
                };
                println!(
                    "CANCEL,{count},{control},{trial},{},{},{:.6},{:.6},{:.6},{:.6}",
                    a.0, b.0, a.1, b.1, a.2, b.2
                );
            }
        }
    }
}

#[test]
fn scan_cancellation_rolls_back_new_tracks_and_reuses_connection() {
    use rusqlite::hooks::Action;
    use std::sync::atomic::AtomicUsize;
    let fixture = Fixture::new();
    let root = fixture.0.join("music");
    fs::create_dir(&root).unwrap();
    for i in 0..1024 {
        fs::write(root.join(format!("{i:04}.wav")), b"stub audio").unwrap();
    }
    let db = fixture.0.join("catalog.sqlite");
    let mut library = Library::open(&db).unwrap();
    library.add_root(&root).unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(AtomicUsize::new(0));
    let (flag, observed) = (Arc::clone(&cancelled), Arc::clone(&seen));
    library
        .connection
        .update_hook(Some(move |action: Action, _: &str, table: &str, _: i64| {
            if action == Action::SQLITE_INSERT && table == "tracks" {
                observed.fetch_add(1, Ordering::Relaxed);
                flag.store(true, Ordering::Relaxed);
            }
        }))
        .unwrap();
    let extract = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
        Ok(Track {
            path: path.to_str().unwrap().to_owned(),
            title: "Staged song".into(),
            artist: "artist".into(),
            album: "album".into(),
            duration_seconds: Some(1.0),
        })
    };
    let error = library
        .with_scan_cancellation(Arc::clone(&cancelled), |lib, flag| {
            lib.scan_with_probe(&root, flag, || Ok(()), extract)
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "Music scan cancelled");
    let count = seen.load(Ordering::Relaxed);
    assert!(count > 0 && count < 1024);
    assert!(library.connection.is_autocommit());
    library
        .connection
        .update_hook(None::<fn(Action, &str, &str, i64)>)
        .unwrap();
    let mut other = Library::open(&db).unwrap();
    other.connection.busy_timeout(Duration::ZERO).unwrap();
    assert!(other.search("Staged", 50).unwrap().is_empty());
    assert_eq!(
        other
            .connection
            .query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    other
        .connection
        .execute(
            "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
            [],
        )
        .unwrap();
    other
        .connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap()
        .rollback()
        .unwrap();
    // Old cancellation flag remains set; the next job can use a fresh flag.
    let fresh = Arc::new(AtomicBool::new(false));
    let summary = library
        .with_scan_cancellation(fresh, |lib, flag| {
            lib.scan_with_probe(&root, flag, || Ok(()), extract)
        })
        .unwrap();
    assert_eq!((summary.indexed, summary.removed), (1024, 0));
    assert_eq!(
        other
            .connection
            .query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1024
    );
    assert_eq!(other.search("Staged", 50).unwrap().len(), 50);
    assert!(cancelled.load(Ordering::Relaxed));
    assert!(fs::read(root.join("0000.wav")).unwrap() == b"stub audio");
}

#[test]
fn sparse_removal_resolves_live_ids_and_preserves_other_root_queue_and_fts() {
    let fixture = Fixture::new();
    let mut library = Library::open(&fixture.0.join("catalog.sqlite")).unwrap();
    seed(&mut library.connection, 4096);
    let db = &library.connection;
    db.execute_batch(
        "INSERT INTO roots VALUES(2,'/other');
         INSERT INTO tracks VALUES(9000,2,'/other/keep.wav','other','other','artist','album',1);
         CREATE TEMP TABLE scan_prior(track_id INTEGER PRIMARY KEY,path TEXT NOT NULL UNIQUE,identity TEXT NOT NULL);
         CREATE TEMP TABLE scan_seen(path TEXT PRIMARY KEY,identity TEXT NOT NULL,title TEXT,artist TEXT,album TEXT,duration REAL);
         INSERT INTO scan_prior SELECT id,path,identity FROM tracks WHERE root_id=1;
         INSERT INTO scan_seen(path,identity) SELECT path,identity FROM scan_prior WHERE path NOT LIKE '%0000003.wav';
         CREATE TEMP TABLE scan_confirmed(track_id INTEGER PRIMARY KEY);
         INSERT INTO scan_confirmed SELECT track_id FROM scan_prior WHERE path NOT LIKE '%0000003.wav';
         UPDATE tracks SET id=9001 WHERE path='/library/track-0000003.wav';
         INSERT INTO queue_items(track_id,identity) VALUES(9000,'other'),(9001,'fixture');
         UPDATE queue_state SET cursor=1;",
    ).unwrap();
    assert!(!scan_catalog_changed_by_id(db, 1).unwrap());
    assert!(!stage_sparse_removals(db, 4095, 4094).unwrap());
    assert!(!stage_sparse_removals(db, 4096, 4096).unwrap());
    assert!(!stage_sparse_removals(db, 4096, 4094).unwrap());
    assert!(stage_sparse_removals(db, 4096, 4095).unwrap());
    assert_eq!(db.execute(
        "DELETE FROM tracks WHERE id IN (SELECT t.id FROM scan_removed r CROSS JOIN tracks t ON t.path=r.path WHERE t.root_id=?1)",
        [1],
    ).unwrap(),1);
    assert_eq!(
        db.query_row("SELECT count(*) FROM tracks WHERE root_id=1", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        4095
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM tracks WHERE id=9001", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM queue_items WHERE id=2", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row("SELECT cursor FROM queue_state", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM queue_items WHERE track_id=9000",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert!(library.search("special", 50).unwrap().is_empty());
    assert_eq!(
        library.search("other", 50).unwrap()[0].path,
        "/other/keep.wav"
    );
}

#[test]
fn scan_sparse_removal_keeps_existing_queue_and_resolves_exact_catalog() {
    let fixture = Fixture::new();
    let root = fixture.0.join("music");
    fs::create_dir(&root).unwrap();
    for i in 0..4096 {
        fs::write(root.join(format!("{i:04}.wav")), b"fixture").unwrap();
    }
    let mut lib = Library::open(&fixture.0.join("catalog.sqlite")).unwrap();
    lib.add_root(&root).unwrap();
    let cancelled = AtomicBool::new(false);
    let extract = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
        Ok(Track {
            path: path.to_str().unwrap().into(),
            title: path.file_stem().unwrap().to_str().unwrap().into(),
            artist: "fixture".into(),
            album: "album".into(),
            duration_seconds: Some(1.),
        })
    };
    assert_eq!(
        lib.scan_with_probe(&root, &cancelled, || Ok(()), extract)
            .unwrap()
            .indexed,
        4096
    );
    let kept = lib.enqueue(&root.join("0000.wav")).unwrap();
    let removed = lib.enqueue(&root.join("0001.wav")).unwrap();
    fs::remove_file(root.join("0001.wav")).unwrap();
    let summary = lib
        .scan_with_probe(&root, &cancelled, || Ok(()), extract)
        .unwrap();
    assert_eq!(
        (summary.unchanged, summary.indexed, summary.removed),
        (4095, 0, 1)
    );
    assert_eq!(
        lib.connection
            .query_row("SELECT count(*) FROM scan_removed", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    let queue = lib.queue().unwrap();
    assert_eq!(queue.iter().map(|q| q.id).collect::<Vec<_>>(), vec![kept]);
    assert_ne!(kept, removed);
    assert!(lib.search("0001", 50).unwrap().is_empty());
    assert_eq!(lib.search("0000", 50).unwrap().len(), 1);
    assert_eq!(
        lib.scan_with_probe(&root, &cancelled, || Ok(()), extract)
            .unwrap()
            .removed,
        0
    );
    lib.connection
        .execute(
            "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
            [],
        )
        .unwrap();
}

#[test]
#[ignore = "paired sparse deletion writer segment on 100K disposable SQLite catalog"]
fn compare_sparse_removal_writer_latency() {
    let fixture = Fixture::new();
    let mut library = Library::open(&fixture.0.join("catalog.sqlite")).unwrap();
    seed(&mut library.connection, 100_000);
    let db = &library.connection;
    db.execute_batch("CREATE TEMP TABLE scan_prior(track_id INTEGER PRIMARY KEY,path TEXT NOT NULL UNIQUE,identity TEXT NOT NULL);
        CREATE TEMP TABLE scan_seen(path TEXT PRIMARY KEY,identity TEXT NOT NULL,title TEXT,artist TEXT,album TEXT,duration REAL);
        CREATE TEMP TABLE scan_confirmed(track_id INTEGER PRIMARY KEY);
        INSERT INTO scan_prior SELECT id,path,identity FROM tracks WHERE root_id=1;
        INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE id%195=0 LIMIT 512;
        UPDATE queue_state SET cursor=1;").unwrap();
    ensure_queue_track_index(db).unwrap();
    let snapshot = |sql: &str| {
        let mut s = db.prepare(sql).unwrap();
        s.query_map([], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let queue = snapshot("SELECT track_id FROM queue_items ORDER BY id");
    for n in [1usize, 16, 256] {
        db.execute_batch("DELETE FROM scan_seen; DELETE FROM scan_confirmed;")
            .unwrap();
        db.execute(
            "INSERT INTO scan_seen(path,identity) SELECT path,identity FROM tracks WHERE id>?1",
            [n as i64],
        )
        .unwrap();
        db.execute(
            "INSERT INTO scan_confirmed SELECT track_id FROM scan_prior WHERE track_id>?1",
            [n as i64],
        )
        .unwrap();
        let expected: Vec<_> = queue.iter().copied().filter(|id| *id > n as i64).collect();
        let run = |candidate: bool| {
            let mut staging = 0.;
            if candidate {
                db.execute_batch("BEGIN;").unwrap();
                let started = Instant::now();
                assert!(stage_sparse_removals(db, 100_000, 100_000 - n).unwrap());
                db.execute_batch("COMMIT;").unwrap();
                staging = started.elapsed().as_secs_f64() * 1000.;
            }
            db.execute_batch("BEGIN IMMEDIATE;").unwrap();
            let start = Instant::now();
            let removed = if candidate {
                delete_sparse_removals(db, 1).unwrap()
            } else {
                db.execute("DELETE FROM tracks WHERE root_id=?1 AND path NOT IN (SELECT path FROM scan_seen)",[1]).unwrap()
            };
            let ms = start.elapsed().as_secs_f64() * 1000.;
            assert_eq!(removed, n);
            assert_eq!(
                db.query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                100_000 - n as i64
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM tracks WHERE id<=?1",
                    [n as i64],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
            assert_eq!(
                snapshot("SELECT track_id FROM queue_items ORDER BY id"),
                expected
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM search WHERE search MATCH 'catalog'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                100_000 - n as i64
            );
            db.execute_batch("ROLLBACK;").unwrap();
            assert_eq!(
                snapshot("SELECT track_id FROM queue_items ORDER BY id"),
                queue
            );
            assert_eq!(
                db.query_row("SELECT cursor FROM queue_state", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                1
            );
            (ms, staging)
        };
        for pair in 0..16 {
            let control = pair % 4 >= 2;
            let (old, new) = if pair % 2 == 0 {
                (run(false), run(!control))
            } else {
                let b = run(!control);
                (run(false), b)
            };
            println!(
                "SPARSE_REMOVE,{n},{pair},{control},{:.6},{:.6},{:.6}",
                old.0, new.0, new.1
            );
        }
    }
}

#[test]
#[ignore = "paired actual WAL queue admission during sparse publication, owned synthetic catalog"]
fn compare_sparse_removal_queue_admission() {
    use std::sync::mpsc;

    let fixture = Fixture::new();
    let root = fixture.0.join("library");
    fs::create_dir(&root).unwrap();
    let retained = root.join("retained.wav");
    fs::write(&retained, b"owned retained queue fixture").unwrap();
    let db_path = fixture.0.join("catalog.sqlite");
    let mut lib = Library::open(&db_path).unwrap();
    lib.add_root(&root).unwrap();
    let root_id: i64 = lib
        .connection
        .query_row("SELECT id FROM roots", [], |r| r.get(0))
        .unwrap();
    let retained_identity = identity(&fs::metadata(&retained).unwrap());
    {
        let tx = lib.connection.transaction().unwrap();
        let mut insert=tx.prepare("INSERT INTO tracks(id,root_id,path,identity,title,artist,album,duration) VALUES(?1,?2,?3,?4,'catalog','artist','album',10.)").unwrap();
        for id in 1..=100_000i64 {
            let path = if id == 100_000 {
                retained.clone()
            } else {
                root.join(format!("{id:07}.wav"))
            };
            let witness = if id == 100_000 {
                retained_identity.as_str()
            } else {
                "fixture"
            };
            insert
                .execute(params![id, root_id, path.to_str().unwrap(), witness])
                .unwrap();
        }
        drop(insert);
        tx.commit().unwrap();
    }
    let first = lib.enqueue(&retained).unwrap();
    let session = lib.open_queued_session(Some(first)).unwrap();
    let paused = QueuePlayback {
        queue_id: first,
        session_epoch: session.session_epoch,
        position_us: 123_456,
        state: "Paused".into(),
    };
    assert!(lib.save_queue_playback(&paused).unwrap());
    for _ in 1..511 {
        lib.enqueue(&retained).unwrap();
    }
    let db = &lib.connection;
    db.execute_batch("CREATE TEMP TABLE scan_prior(track_id INTEGER PRIMARY KEY,path TEXT NOT NULL UNIQUE,identity TEXT NOT NULL);
        CREATE TEMP TABLE scan_seen(path TEXT PRIMARY KEY,identity TEXT NOT NULL,title TEXT,artist TEXT,album TEXT,duration REAL);
        CREATE TEMP TABLE scan_confirmed(track_id INTEGER PRIMARY KEY);
        CREATE TEMP TABLE original_removed AS SELECT * FROM tracks WHERE id<=256;
        INSERT INTO scan_prior SELECT id,path,identity FROM tracks;").unwrap();
    let original_queue = lib
        .queue()
        .unwrap()
        .iter()
        .map(|q| q.id)
        .collect::<Vec<_>>();
    ensure_queue_track_index(db).unwrap();
    for n in [1usize, 16, 256] {
        db.execute_batch("DELETE FROM scan_seen; DELETE FROM scan_confirmed;")
            .unwrap();
        db.execute(
            "INSERT INTO scan_seen(path,identity) SELECT path,identity FROM tracks WHERE id>?1",
            [n as i64],
        )
        .unwrap();
        db.execute(
            "INSERT INTO scan_confirmed SELECT track_id FROM scan_prior WHERE track_id>?1",
            [n as i64],
        )
        .unwrap();
        let run = |candidate: bool| {
            let mut stage_ms = 0.;
            if candidate {
                db.execute_batch("BEGIN;").unwrap();
                let start = Instant::now();
                assert!(stage_sparse_removals(db, 100_000, 100_000 - n).unwrap());
                db.execute_batch("COMMIT;").unwrap();
                stage_ms = start.elapsed().as_secs_f64() * 1000.;
            }
            let (ready_tx, ready_rx) = mpsc::sync_channel(0);
            let (go_tx, go_rx) = mpsc::sync_channel(0);
            let (busy_tx, busy_rx) = mpsc::sync_channel(0);
            // Open the real queue connection before taking the scan writer.
            // The zero-wait control proves it actually encounters the lock,
            // rather than assuming a concurrent thread was scheduled.
            let (wait_ms, hold_ms, new_id) = std::thread::scope(|scope| {
                let db_path = &db_path;
                let retained = &retained;
                let worker = scope.spawn(move || {
                    let mut queue = Library::open(db_path).unwrap();
                    queue.connection.busy_timeout(Duration::ZERO).unwrap();
                    ready_tx.send(()).unwrap();
                    go_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    let started = Instant::now();
                    let error = queue.enqueue(retained).unwrap_err();
                    assert_eq!(
                        error
                            .downcast_ref::<rusqlite::Error>()
                            .and_then(rusqlite::Error::sqlite_error_code),
                        Some(rusqlite::ErrorCode::DatabaseBusy)
                    );
                    queue
                        .connection
                        .busy_timeout(Duration::from_secs(5))
                        .unwrap();
                    busy_tx.send(()).unwrap();
                    let id = queue.enqueue(retained).unwrap();
                    (started.elapsed().as_secs_f64() * 1000., id)
                });
                ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                db.execute_batch("BEGIN IMMEDIATE;").unwrap();
                go_tx.send(()).unwrap();
                busy_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let started = Instant::now();
                assert!(!scan_catalog_changed_by_id(db, root_id).unwrap());
                let removed = if candidate {
                    delete_sparse_removals(db, root_id).unwrap()
                } else {
                    db.execute("DELETE FROM tracks WHERE root_id=?1 AND path NOT IN (SELECT path FROM scan_seen)",[root_id]).unwrap()
                };
                assert_eq!(removed, n);
                db.execute_batch("COMMIT;").unwrap();
                let hold_ms = started.elapsed().as_secs_f64() * 1000.;
                let (wait_ms, id) = worker.join().unwrap();
                (wait_ms, hold_ms, id)
            });
            let queue = lib.queue().unwrap();
            assert_eq!(queue.len(), 512);
            assert_eq!(
                queue[..511].iter().map(|q| q.id).collect::<Vec<_>>(),
                original_queue
            );
            assert_eq!(queue[511].id, new_id);
            assert_eq!(queue[511].path, retained.to_str().unwrap());
            assert!(queue.iter().all(|q| q.unchanged));
            let saved=db.query_row("SELECT p.queue_id,p.session_epoch,p.position_us,p.state FROM queue_playback p JOIN queue_state s ON s.cursor=p.queue_id JOIN queue_session e ON e.epoch=p.session_epoch WHERE p.singleton=1",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,String>(3)?))).unwrap();
            assert_eq!(
                saved,
                (
                    paused.queue_id,
                    paused.session_epoch,
                    paused.position_us,
                    paused.state.clone()
                )
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                100_000 - n as i64
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM tracks WHERE id<=?1",
                    [n as i64],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM search WHERE search MATCH 'catalog'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                100_000 - n as i64
            );
            // Restore the exact fixture outside the measured section.
            db.execute("DELETE FROM queue_items WHERE id=?1", [new_id])
                .unwrap();
            db.execute(
                "INSERT INTO tracks SELECT * FROM original_removed WHERE id<=?1",
                [n as i64],
            )
            .unwrap();
            assert_eq!(
                db.query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                100_000
            );
            (wait_ms, hold_ms, stage_ms)
        };
        for pair in 0..12 {
            let control = pair % 4 >= 2;
            let (a, b) = if pair % 2 == 0 {
                (run(false), run(!control))
            } else {
                let b = run(!control);
                (run(false), b)
            };
            println!(
                "SPARSE_WAL,{n},{pair},{control},{:.6},{:.6},{:.6},{:.6},{:.6}",
                a.0, b.0, a.1, b.1, b.2
            );
        }
    }
}
