//! Bounded own-executable Mermaid raster worker. Linux native ARGB32 protocol.
use std::{
    io::{Read, Write},
    process::{Command, ExitCode, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
const MAX_SOURCE: usize = 65536;
const MAX_PIXELS: usize = 4 * 1024 * 1024;
static ACTIVE: AtomicBool = AtomicBool::new(false);
struct Worker(std::process::Child);
impl std::ops::Deref for Worker {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for Worker {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release);
    }
}
pub fn worker_entry() -> Option<ExitCode> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--jwm-mermaid-worker") {
        return None;
    }
    let width = args.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Some(if worker(width).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}
#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}
pub fn render(source: &str, width: u32, cancelled: &AtomicBool) -> Result<Frame, String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let budget = Duration::from_secs(3);
    let started = Instant::now();
    while ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        if cancelled.load(Ordering::Relaxed) || started.elapsed() > budget {
            return Err("cancelled or busy".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _slot = Slot;
    if source.len() > MAX_SOURCE || !(32..=2048).contains(&width) {
        return Err("request bounds".into());
    }
    let mut child = Worker(
        Command::new("/proc/self/exe")
            .args(["--jwm-mermaid-worker", &width.to_string()])
            .env_clear()
            .env("HOME", "/nonexistent")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?,
    );
    let mut input = child.stdin.take().unwrap();
    let owned = source.as_bytes().to_vec();
    let writer = std::thread::spawn(move || input.write_all(&owned));
    let output = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        output
            .take((MAX_PIXELS * 4 + 17) as u64)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let start = started;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => (),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.to_string());
            }
        }
        if cancelled.load(Ordering::Relaxed) || start.elapsed() > budget {
            let _ = child.kill();
            let _ = child.wait();
            let _ = writer.join();
            let _ = reader.join();
            return Err("worker deadline".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let _ = writer.join();
    let mut bytes = reader
        .join()
        .map_err(|_| "worker reader panic")?
        .map_err(|e| e.to_string())?;
    if !status.success() || bytes.len() < 16 || &bytes[..4] != b"JMC1" {
        return Err("worker rejected/crashed".into());
    }
    let w = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let h = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let length = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    if w == 0
        || w > width
        || h == 0
        || h > 4096
        || w as usize * h as usize > MAX_PIXELS
        || length != w as usize * h as usize * 4
        || bytes.len() != 16 + length
    {
        return Err("worker protocol bounds".into());
    }
    bytes.copy_within(16.., 0);
    bytes.truncate(length);
    Ok(Frame {
        width: w,
        height: h,
        pixels: bytes,
    })
}
fn worker(width: u32) -> Result<(), String> {
    limits()?;
    let mut source = String::new();
    std::io::stdin()
        .take((MAX_SOURCE + 1) as u64)
        .read_to_string(&mut source)
        .map_err(|e| e.to_string())?;
    if source.len() > MAX_SOURCE || !(32..=2048).contains(&width) {
        return Err("source bounds".into());
    }
    // Warm the renderer's private font cache before closing file/network access.
    mermaid_rs_renderer::render("flowchart LR\n A-->B").map_err(|e| e.to_string())?;
    let mut options = resvg::usvg::Options::default();
    options.fontdb_mut().load_system_fonts();
    // Convert trusted system font files into bounded owned bytes before denying I/O.
    let paths: std::collections::BTreeSet<_> = options
        .fontdb
        .faces()
        .filter(|face| {
            face.weight.0 == 400
                && face.style == resvg::usvg::fontdb::Style::Normal
                && face.families.iter().any(|(name, _)| {
                    matches!(
                        name.as_str(),
                        "DejaVu Sans" | "DejaVu Serif" | "Noto Sans CJK SC"
                    )
                })
        })
        .filter_map(|face| match &face.source {
            resvg::usvg::fontdb::Source::File(path) => Some(path.clone()),
            _ => None,
        })
        .collect();
    let mut fonts = resvg::usvg::fontdb::Database::new();
    let mut total = 0usize;
    for path in paths {
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .map_err(|e| e.to_string())?
            .take(32 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        total += bytes.len();
        if bytes.len() > 32 * 1024 * 1024 || total > 128 * 1024 * 1024 {
            return Err("font bounds".into());
        }
        fonts.load_font_data(bytes);
    }
    fonts.set_sans_serif_family("DejaVu Sans");
    options.fontdb = std::sync::Arc::new(fonts);
    options.font_family = "DejaVu Sans".into();
    options.image_href_resolver = resvg::usvg::ImageHrefResolver {
        resolve_string: Box::new(|_, _| None),
        resolve_data: Box::new(|_, _, _| None),
    };
    options.resources_dir = None;
    if options.fontdb.faces().next().is_none() {
        return Err("fonts unavailable".into());
    }
    restrict()?;
    if source
        .lines()
        .any(|line| line.trim_start().starts_with("%%{"))
        || source.trim_start().starts_with("---")
    {
        return Err("diagram configuration disabled".into());
    }
    let parsed = mermaid_rs_renderer::parse_mermaid(&source).map_err(|e| e.to_string())?;
    if !matches!(
        parsed.graph.kind,
        mermaid_rs_renderer::ir::DiagramKind::Flowchart
            | mermaid_rs_renderer::ir::DiagramKind::Sequence
            | mermaid_rs_renderer::ir::DiagramKind::Class
            | mermaid_rs_renderer::ir::DiagramKind::State
            | mermaid_rs_renderer::ir::DiagramKind::Er
    ) || parsed.graph.nodes.is_empty()
    {
        return Err("unsupported or empty diagram".into());
    }
    if parsed.graph.nodes.len() > 256
        || parsed.graph.edges.len() > 512
        || !parsed.graph.node_links.is_empty()
    {
        return Err("graph/interactive bounds".into());
    }
    let svg = mermaid_rs_renderer::render(&source).map_err(|e| e.to_string())?;
    if ["<image ", "<foreignObject", "<script", "<a "]
        .iter()
        .any(|tag| svg.contains(tag))
    {
        return Err("non-inert SVG output".into());
    }
    if svg.len() > 2 * 1024 * 1024 {
        return Err("SVG bounds".into());
    }
    let tree = resvg::usvg::Tree::from_str(&svg, &options).map_err(|e| e.to_string())?;
    let scale = width as f32 / tree.size().width();
    let height = (tree.size().height() * scale).ceil() as u32;
    if height == 0 || height > 4096 || width as usize * height as usize > MAX_PIXELS {
        return Err("pixel bounds".into());
    }
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height).ok_or("allocation")?;
    pixmap.fill(resvg::tiny_skia::Color::WHITE);
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    // Cairo Format::ARgb32: native-endian premultiplied 0xAARRGGBB.
    for pixel in pixmap.data_mut().chunks_exact_mut(4) {
        let native = u32::from_be_bytes([pixel[3], pixel[0], pixel[1], pixel[2]]).to_ne_bytes();
        pixel.copy_from_slice(&native);
    }
    let mut out = std::io::stdout().lock();
    out.write_all(b"JMC1").map_err(|e| e.to_string())?;
    for value in [width, height, pixmap.data().len() as u32] {
        out.write_all(&value.to_le_bytes())
            .map_err(|e| e.to_string())?;
    }
    out.write_all(pixmap.data()).map_err(|e| e.to_string())
}
fn limits() -> Result<(), String> {
    unsafe {
        for (kind, value) in [
            (libc::RLIMIT_AS, 512 * 1024 * 1024),
            (libc::RLIMIT_CPU, 2),
            (libc::RLIMIT_CORE, 0),
            (libc::RLIMIT_NOFILE, 32),
            (libc::RLIMIT_FSIZE, 0),
        ] {
            let limit = libc::rlimit {
                rlim_cur: value,
                rlim_max: value,
            };
            if libc::setrlimit(kind, &limit) != 0 {
                return Err("resource limit".into());
            }
        }
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 || libc::getppid() == 1 {
            return Err("parent exited".into());
        }
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err("no new privileges".into());
        }
    }
    Ok(())
}
fn restrict() -> Result<(), String> {
    #[cfg(target_arch = "x86_64")]
    let arch = 0xc000003e;
    #[cfg(target_arch = "aarch64")]
    let arch = 0xc00000b7;
    let stmt = |code, k| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let mut filter = vec![
        stmt(0x20, 4),
        libc::sock_filter {
            code: 0x15,
            jt: 1,
            jf: 0,
            k: arch,
        },
        stmt(0x06, 0x80000000),
        stmt(0x20, 0),
        // Reject the x32 syscall namespace instead of bypassing exact denials.
        libc::sock_filter {
            code: 0x35,
            jt: 0,
            jf: 1,
            k: 0x40000000,
        },
        stmt(0x06, 0x80000000),
    ];
    for number in [
        libc::SYS_openat,
        libc::SYS_openat2,
        libc::SYS_socket,
        libc::SYS_connect,
        libc::SYS_execve,
        libc::SYS_execveat,
        libc::SYS_clone,
        libc::SYS_clone3,
    ] {
        filter.push(libc::sock_filter {
            code: 0x15,
            jt: 0,
            jf: 1,
            k: number as u32,
        });
        filter.push(stmt(0x06, 0x00050000 | libc::EPERM as u32));
    }
    #[cfg(target_arch = "x86_64")]
    for number in [libc::SYS_open, libc::SYS_fork, libc::SYS_vfork] {
        filter.push(libc::sock_filter {
            code: 0x15,
            jt: 0,
            jf: 1,
            k: number as u32,
        });
        filter.push(stmt(0x06, 0x00050000 | libc::EPERM as u32));
    }
    filter.push(stmt(0x06, 0x7fff0000));
    let prog = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    if unsafe { libc::prctl(libc::PR_SET_SECCOMP, 2, &prog) } != 0 {
        return Err("seccomp".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelled_requests_do_not_acquire_or_spawn_workers() {
        let cancelled = AtomicBool::new(true);
        assert!(render("flowchart LR\n A-->B", 400, &cancelled).is_err());
        assert!(!ACTIVE.load(Ordering::Relaxed));
        invalid_dimensions_release_worker_slot();
    }
    fn invalid_dimensions_release_worker_slot() {
        let flag = AtomicBool::new(false);
        assert!(render("flowchart LR\n A-->B", 0, &flag).is_err());
        assert!(!ACTIVE.load(Ordering::Relaxed));
    }
}
