    #[test]
    #[ignore = "local same-binary baseline vs candidate; not a native-display benchmark"]
    fn benchmark_walk_stamp() {
        let fixture = Fixture::new("walk-stamp-bench");
        let root = fixture.root();
        let dirs: usize = std::env::var("WALK_BENCH_DIRS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20);
        for d in 0..dirs {
            let sub = root.join(format!("dir {d} 中文"));
            fs::create_dir(&sub).unwrap();
            for i in 0..500 {
                let marker = if i % 250 == 0 { "needle" } else { "ordinary" };
                fs::write(
                    sub.join(format!("{:05} note.md", i * 317 % 500)),
                    format!("# Title {d} {i}\n{marker} stable body"),
                )
                .unwrap();
            }
        }
        let initial = fixture.scan("needle");
        assert!(initial.index_error.is_none());
        assert_eq!(initial.rows.len(), 2 * dirs);
        let ddl = "CREATE TEMP TABLE observed(path BLOB PRIMARY KEY) WITHOUT ROWID;";
        for trial in 0..18 {
            let run = |legacy| {
                let start = Instant::now();
                let snapshot = if legacy {
                    indexed_baseline(
                        &root,
                        None,
                        &fixture.cache(),
                        "needle",
                        Arc::new(AtomicBool::new(false)),
                        ddl,
                    )
                } else {
                    indexed_with_observed_layout(
                        &root,
                        None,
                        &fixture.cache(),
                        "needle",
                        Arc::new(AtomicBool::new(false)),
                        ddl,
                    )
                }
                .unwrap();
                let elapsed = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(snapshot.rows, initial.rows);
                assert_eq!(snapshot.versions, initial.versions);
                assert_eq!(snapshot.metrics.observed, 500 * dirs);
                assert_eq!(snapshot.metrics.reused, 500 * dirs);
                assert_eq!(snapshot.metrics.read_files, 0);
                assert!(snapshot.index_error.is_none());
                elapsed
            };
            let (a, b) = if trial % 2 == 0 {
                (run(true), run(false))
            } else {
                let b = run(false);
                (run(true), b)
            };
            println!("WALK_STAMP_PAIR {trial},{a:.6},{b:.6}");
        }
    }
