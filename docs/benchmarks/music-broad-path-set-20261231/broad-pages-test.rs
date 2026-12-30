#[cfg(test)]
mod broad_path_page_probe {
    use super::*;
    #[test]
    #[ignore = "paired broad scan fixture"]
    fn broad_path_pages() {
        let base = PathBuf::from(std::env::var_os("JWM_SCAN_PAIR_FIXTURE").unwrap());
        assert_eq!(
            std::fs::read(base.join(".jwm-scan-benchmark")).unwrap(),
            b"owned synthetic scan fixture\n"
        );
        let path = base.join(format!("page-trial-{}.db", std::process::id()));
        assert!(!path.exists());
        std::fs::copy(base.join("broad-template.db"), &path).unwrap();
        let mut lib = Library::open(&path).unwrap();
        let rows = |c: &Connection| {
            let mut q = c.prepare("SELECT id,root_id,path,identity,title,artist,album,duration FROM tracks ORDER BY id").unwrap();
            q.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<f64>>(7)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let before = rows(&lib.connection);
        assert_eq!(before.len(), 100000);
        let expected = before
            .into_iter()
            .filter(|r| Path::new(&r.2).is_file())
            .collect::<Vec<_>>();
        assert_eq!(expected.len(), 80000);
        let queue = serde_json::to_string(&lib.queue().unwrap()).unwrap();
        let checkpoint = |c: &Connection| {
            c.query_row("SELECT queue_id,session_epoch,position_us,state FROM queue_playback WHERE singleton=1",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,String>(3)?))).unwrap()
        };
        let saved = checkpoint(&lib.connection);
        let started = Instant::now();
        let report = lib
            .scan_with_probe(
                &base.join("music"),
                &AtomicBool::new(false),
                || Ok(()),
                |_, _, _| panic!("unchanged re-probed"),
            )
            .unwrap();
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            (
                report.visited,
                report.unchanged,
                report.indexed,
                report.removed,
                report.rejected
            ),
            (80000, 80000, 0, 20000, 0)
        );
        assert_eq!(rows(&lib.connection), expected);
        assert_eq!(serde_json::to_string(&lib.queue().unwrap()).unwrap(), queue);
        assert_eq!(checkpoint(&lib.connection), saved);
        lib.connection
            .execute(
                "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                [],
            )
            .unwrap();
        let pragma = |key: &str| {
            lib.connection
                .query_row(&format!("PRAGMA temp.{key}"), [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let occupied = (pragma("page_count") - pragma("freelist_count")) * pragma("page_size");
        println!("BROAD_PATH_PAGES,{ms:.6},{occupied}");
        drop(lib);
        std::fs::remove_file(path).unwrap();
    }
}
