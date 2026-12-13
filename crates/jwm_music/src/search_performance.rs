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
