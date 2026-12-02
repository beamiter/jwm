//! Warm-filesystem local-provider benchmark. It measures no GTK rendering.
use jwm_file_core::{
    Cancellation, FileEntry, FileProvider, ListError, ListOptions, LocalProvider, Location,
};
use std::{
    fs,
    io::{self, BufRead, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const COUNTS: [usize; 5] = [100, 1_000, 10_000, 100_000, 1_000_000];
const USAGE: &str = "usage: directory_latency [--staged] [samples] [--samples 5..100] [--entries 100,1000,10000,100000,1000000] [--json] [--fixture-root EXISTING_PARENT]\n       directory_latency --observe EXISTING_DIRECTORY --entries SIZE --samples 5..100";

struct Options {
    staged: bool,
    samples: usize,
    counts: Vec<usize>,
    json: bool,
    fixture_parent: PathBuf,
    observed: Option<PathBuf>,
}
impl Options {
    fn parse() -> Result<Self, Box<dyn std::error::Error>> {
        let mut options = Self {
            staged: false,
            samples: 20,
            // Keep the existing default workload. A million files is opt-in.
            counts: COUNTS[..4].to_vec(),
            json: false,
            fixture_parent: std::env::temp_dir(),
            observed: None,
        };
        let mut args = std::env::args_os().skip(1);
        let mut samples_set = false;
        let mut counts_set = false;
        let mut fixture_parent_set = false;
        while let Some(arg) = args.next() {
            let arg = arg.to_str().ok_or(USAGE)?;
            match arg {
                "--staged" => options.staged = true,
                "--json" => options.json = true,
                "--samples" => {
                    if samples_set {
                        return Err(USAGE.into());
                    }
                    options.samples = args
                        .next()
                        .and_then(|value| value.into_string().ok())
                        .ok_or(USAGE)?
                        .parse()?;
                    samples_set = true;
                }
                "--entries" => {
                    if counts_set {
                        return Err(USAGE.into());
                    }
                    let value = args
                        .next()
                        .and_then(|value| value.into_string().ok())
                        .ok_or(USAGE)?;
                    let mut counts = Vec::new();
                    for count in value.split(',') {
                        let count = count.parse::<usize>()?;
                        if !COUNTS.contains(&count) || counts.contains(&count) {
                            return Err(USAGE.into());
                        }
                        counts.push(count);
                    }
                    counts.sort_unstable();
                    options.counts = counts;
                    counts_set = true;
                }
                "--fixture-root" => {
                    options.fixture_parent = args.next().ok_or(USAGE)?.into();
                    fixture_parent_set = true;
                }
                "--observe" if options.observed.is_none() => {
                    options.observed = Some(args.next().ok_or(USAGE)?.into());
                }
                _ if !arg.starts_with('-') && !samples_set => {
                    options.samples = arg.parse()?;
                    samples_set = true;
                }
                _ => return Err(USAGE.into()),
            }
        }
        if !(5..=100).contains(&options.samples) {
            return Err(USAGE.into());
        }
        if options.observed.is_some() {
            if options.counts.len() != 1 || fixture_parent_set {
                return Err(USAGE.into());
            }
            options.staged = true;
            options.json = true;
        }
        Ok(options)
    }
}

struct Fixture(PathBuf);
impl Fixture {
    fn new(parent: &Path) -> io::Result<Self> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let root = parent.join(format!("jwm-files-latency-{}-{nonce}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        Ok(Self(root))
    }
    fn populate(&self, entries: usize) -> io::Result<PathBuf> {
        let path = self.0.join(entries.to_string());
        fs::create_dir(&path)?;
        let started = Instant::now();
        eprintln!("creating {entries} empty files in {}", path.display());
        for index in 0..entries {
            // A single flat directory and stable native names match all sizes.
            // Handles close each iteration; neither file data nor a per-file
            // fsync is needed for a warm, non-durability benchmark fixture.
            drop(fs::File::create_new(path.join(format!("file-{index:06}")))?);
            if entries == 1_000_000 && (index + 1) % 100_000 == 0 {
                eprintln!("created {} / {entries} files", index + 1);
            }
        }
        eprintln!("fixture ready in {:.3}s", started.elapsed().as_secs_f64());
        Ok(path)
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        eprintln!("removing fixture {}", path.display());
        fs::remove_dir_all(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // Only the unique child created by this process is ever removed.
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn percentile(sorted: &[Duration], percent: usize) -> Duration {
    sorted[(sorted.len() * percent).div_ceil(100) - 1]
}
fn ms(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1_000.0
}
fn json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            character if character.is_control() => {
                out.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => out.push(character),
        }
    }
    out.push('"');
    out
}
fn sample(
    options: &Options,
    entries: usize,
    index: usize,
    strategy: &str,
    prefix: Option<Duration>,
    complete: Duration,
) {
    if options.json {
        let prefix = prefix.map_or_else(
            || "null".to_owned(),
            |elapsed| format!("{:.6}", ms(elapsed)),
        );
        println!(
            "{{\"type\":\"sample\",\"scope\":\"local_provider\",\"strategy\":\"{strategy}\",\"entries\":{entries},\"sample\":{index},\"complete_ms\":{:.6},\"prefix_ready_ms\":{prefix},\"validated\":true}}",
            ms(complete)
        );
    } else if options.staged {
        let prefix = prefix.map_or_else(String::new, |elapsed| format!("{:.3}", ms(elapsed)));
        println!("{entries},{index},{strategy},{prefix},{:.3}", ms(complete));
    }
}
fn summary(options: &Options, entries: usize, strategy: &str, timings: &mut [Duration]) {
    timings.sort_unstable();
    if options.json {
        println!(
            "{{\"type\":\"summary\",\"scope\":\"local_provider\",\"strategy\":\"{strategy}\",\"entries\":{entries},\"samples\":{},\"p50_ms\":{:.6},\"p95_ms\":{:.6},\"p99_ms\":{:.6},\"max_ms\":{:.6}}}",
            timings.len(),
            ms(percentile(timings, 50)),
            ms(percentile(timings, 95)),
            ms(percentile(timings, 99)),
            ms(*timings.last().unwrap())
        );
    } else if !options.staged {
        println!(
            "{entries},{},{:.3},{:.3},{:.3}",
            timings.len(),
            ms(percentile(timings, 50)),
            ms(percentile(timings, 95)),
            ms(*timings.last().unwrap())
        );
    }
}
fn watched_sample(
    location: &Location,
    reference: &[FileEntry],
    staged: bool,
) -> Result<(Duration, Option<Duration>), ListError> {
    let start = Instant::now();
    let mut prefix = None;
    let snapshot = if staged {
        LocalProvider.list_with_preview(
            location,
            ListOptions::default(),
            &Cancellation::default(),
            &mut |entries| {
                assert!(prefix.replace((start.elapsed(), entries)).is_none());
            },
        )?
    } else {
        LocalProvider.list_with_watch(location, ListOptions::default(), &Cancellation::default())?
    };
    let complete = start.elapsed();
    assert_eq!(snapshot.entries, reference);
    assert_eq!(snapshot.skipped_entries, 0);
    let prefix = prefix.map(|(elapsed, rows)| {
        assert!(!rows.is_empty());
        assert_eq!(reference.get(..rows.len()), Some(rows.as_slice()));
        elapsed
    });
    Ok((complete, prefix))
}

fn compare_watched_scans(
    location: &Location,
    options: &Options,
    reference: &[FileEntry],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut eager = Vec::with_capacity(options.samples);
    let mut staged_times = Vec::with_capacity(options.samples);
    for index in 1..=options.samples {
        // Alternate order so the same implementation does not always follow the other.
        for staged in [index % 2 == 0, index % 2 != 0] {
            let (complete, prefix) = watched_sample(location, reference, staged)?;
            let strategy = if staged { "staged" } else { "eager" };
            sample(options, reference.len(), index, strategy, prefix, complete);
            if staged {
                staged_times.push(complete);
            } else {
                eager.push(complete);
            }
        }
    }
    summary(options, reference.len(), "eager", &mut eager);
    summary(options, reference.len(), "staged", &mut staged_times);
    Ok(())
}

fn observe_staged(options: &Options, path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    // Borrow the fixture so two independent binaries can scan the very same
    // directory. Warm it with an eager reference before the first timed request.
    let path = fs::canonicalize(path)?;
    let identity = fs::metadata(&path)?;
    let location = Location::Local(path.clone());
    let expected = options.counts[0];
    let warmup = LocalProvider.list(&location, ListOptions::default(), &Cancellation::default())?;
    assert_eq!(warmup.entries.len(), expected);
    assert_eq!(warmup.skipped_entries, 0);
    println!(
        "{{\"type\":\"ready\",\"scope\":\"local_provider\",\"entries\":{expected},\"path\":{},\"device\":{},\"inode\":{}}}",
        json_string(&path.display().to_string()),
        identity.dev(),
        identity.ino(),
    );
    io::stdout().flush()?;
    let mut requests = io::stdin().lock().lines();
    for index in 1..=options.samples {
        if requests.next().transpose()?.as_deref() != Some("measure") {
            return Err("expected one measure request per configured sample".into());
        }
        let (complete, prefix) = watched_sample(&location, &warmup.entries, true)?;
        sample(options, expected, index, "staged", prefix, complete);
        io::stdout().flush()?;
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = Options::parse()?;
    if let Some(path) = &options.observed {
        return observe_staged(&options, path);
    }
    let fixture = Fixture::new(&options.fixture_parent)?;
    if options.json {
        println!(
            "{{\"type\":\"metadata\",\"scope\":\"local_provider\",\"fixture\":{},\"fixture_kind\":\"flat_empty_regular_files\",\"cache\":\"creation_and_explicit_warmup_no_eviction\",\"excludes\":[\"GTK\",\"fixture_creation\",\"cleanup\"],\"os\":\"{}\",\"arch\":\"{}\"}}",
            json_string(&fixture.0.display().to_string()),
            std::env::consts::OS,
            std::env::consts::ARCH
        );
    } else {
        println!(
            "measure: local-provider snapshot; warm metadata; {}-{}; fixture: {}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            fixture.0.display()
        );
        if options.staged {
            println!("entries,sample,strategy,prefix_ready_ms,complete_ms");
        } else {
            println!("entries,samples,p50_ms,p95_ms,max_ms");
        }
    }
    for &entries in &options.counts {
        let path = fixture.populate(entries)?;
        let location = Location::Local(path.clone());
        let warmup =
            LocalProvider.list(&location, ListOptions::default(), &Cancellation::default())?;
        assert_eq!(warmup.entries.len(), entries);
        assert_eq!(warmup.skipped_entries, 0);
        if options.staged {
            compare_watched_scans(&location, &options, &warmup.entries)?;
        } else {
            drop(warmup);
            let mut timings = Vec::with_capacity(options.samples);
            for index in 1..=options.samples {
                let start = Instant::now();
                let snapshot = LocalProvider.list(
                    &location,
                    ListOptions::default(),
                    &Cancellation::default(),
                )?;
                let complete = start.elapsed();
                assert_eq!(snapshot.entries.len(), entries);
                assert_eq!(snapshot.skipped_entries, 0);
                sample(&options, entries, index, "snapshot", None, complete);
                timings.push(complete);
            }
            summary(&options, entries, "snapshot", &mut timings);
        }
        fixture.remove(&path)?;
    }
    Ok(())
}
