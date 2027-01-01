use std::{
    fs,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    time::Instant,
};
type Record = (std::ffi::OsString, [u64; 3], [i64; 4]);
fn run(dir: &fs::File, baseline: bool) -> (Vec<Record>, u128) {
    let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    let mut rows = Vec::with_capacity(20_000);
    let now = Instant::now();
    let mut member = path.clone();
    for entry in fs::read_dir(&path).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        member.push(&name);
        let m = if baseline {
            fs::symlink_metadata(&member)
        } else {
            entry.metadata()
        }
        .unwrap();
        rows.push((
            name,
            [m.dev(), m.ino(), m.len()],
            [m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()],
        ));
        member.clear();
        member.push(&path);
    }
    let ns = now.elapsed().as_nanos();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    (rows, ns)
}
fn main() {
    let root = std::env::args()
        .nth(1)
        .expect("new empty fixture directory");
    let root = Path::new(&root);
    assert!(!root.exists());
    fs::create_dir_all(root).unwrap();
    let mut nested = root.to_path_buf();
    let count = 20_000;
    for i in 0..8 {
        nested.push(format!("long-directory-{i:02}-0123456789abcdef"));
    }
    fs::create_dir_all(&nested).unwrap();
    for i in 0..count {
        fs::write(
            nested.join(format!("{:05}-测试.md", i * 7919 % count)),
            b"fixture",
        )
        .unwrap();
    }
    let dir = fs::File::open(&nested).unwrap();
    let (expected, _) = run(&dir, true);
    assert_eq!(expected.len(), count);
    for i in 0..36 {
        let a = || run(&dir, true);
        let b = || run(&dir, false);
        let (kind, (x, s), (y, t)) = match i % 3 {
            0 => ("AB", a(), b()),
            1 => ("BA", b(), a()),
            _ => ("AA", a(), a()),
        };
        assert_eq!(x, expected);
        assert_eq!(y, expected);
        println!("{i},{kind},{s},{t}");
    }
    fs::remove_dir_all(root).unwrap();
}
