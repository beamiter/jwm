//! Cross-backend GL/GLES program binary disk cache for shared `glow` materials.
//!
//! Caches linked shader binaries under `$XDG_CACHE_HOME/jwm/celestial-shaders`
//! (or `$HOME/.cache/jwm/celestial-shaders`) using private `0600` atomic writes
//! and `O_NOFOLLOW | O_NONBLOCK` reads. Each entry binds the driver identity
//! (`GL_VENDOR` / `GL_RENDERER` / `GL_VERSION`), API dialect and both prepared
//! shader sources with a deterministic 64-bit hash so driver updates or source
//! edits transparently trigger a clean recompile.
use super::gl_material;
use glow::HasContext;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_SHADER_CACHE_BYTES: u64 = 16 * 1024 * 1024;
const MAGIC: [u8; 4] = *b"JWCB";
const VERSION: u32 = 1;
const HEADER_BYTES: usize = 4 + 4 + 8 + 8 + 8 + 4;

static WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);
static CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);
static CACHE_WRITES: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ShaderCacheStats {
    pub(crate) hits: u64,
    pub(crate) misses: u64,
    pub(crate) writes: u64,
}

pub(crate) fn stats() -> ShaderCacheStats {
    ShaderCacheStats {
        hits: CACHE_HITS.load(Ordering::Relaxed),
        misses: CACHE_MISSES.load(Ordering::Relaxed),
        writes: CACHE_WRITES.load(Ordering::Relaxed),
    }
}

/// Deterministic FNV-1a 64-bit hash stable across process restarts and Rust toolchains.
fn fnv1a_64(parts: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in parts {
        for &byte in *part {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x00000100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x00000100000001b3);
    }
    hash
}

fn encode_binary(
    driver_hash: u64,
    vert_hash: u64,
    frag_hash: u64,
    format: u32,
    binary: &[u8],
) -> Option<Vec<u8>> {
    let total = HEADER_BYTES.checked_add(binary.len())?;
    if binary.is_empty() || total as u64 > MAX_SHADER_CACHE_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&driver_hash.to_le_bytes());
    out.extend_from_slice(&vert_hash.to_le_bytes());
    out.extend_from_slice(&frag_hash.to_le_bytes());
    out.extend_from_slice(&format.to_le_bytes());
    out.extend_from_slice(binary);
    Some(out)
}

fn decode_binary(
    encoded: &[u8],
    expected_driver: u64,
    expected_vert: u64,
    expected_frag: u64,
) -> Option<(u32, &[u8])> {
    if encoded.len() <= HEADER_BYTES
        || encoded.get(..4)? != MAGIC
        || u32::from_le_bytes(encoded.get(4..8)?.try_into().ok()?) != VERSION
        || u64::from_le_bytes(encoded.get(8..16)?.try_into().ok()?) != expected_driver
        || u64::from_le_bytes(encoded.get(16..24)?.try_into().ok()?) != expected_vert
        || u64::from_le_bytes(encoded.get(24..32)?.try_into().ok()?) != expected_frag
    {
        return None;
    }
    let format = u32::from_le_bytes(encoded.get(32..36)?.try_into().ok()?);
    Some((format, encoded.get(HEADER_BYTES..)?))
}

fn read_cache_file(path: &Path) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "shader cache entry is not a regular file",
        ));
    }
    if metadata.len() > MAX_SHADER_CACHE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "shader cache entry exceeds 16 MiB limit",
        ));
    }
    let mut data = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_SHADER_CACHE_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_SHADER_CACHE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "shader cache entry exceeds 16 MiB limit",
        ));
    }
    Ok(data)
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    Ok(())
}

fn atomic_write_cache_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    if contents.len() as u64 > MAX_SHADER_CACHE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "shader binary exceeds 16 MiB limit",
        ));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_private_dir(parent)?;
    let seq = WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".celestial-shader.tmp-{}-{seq}",
        std::process::id()
    ));
    replace_atomically(path, &tmp, contents)
}

fn replace_atomically(path: &Path, tmp: &Path, contents: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut created = false;
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(tmp)?;
        created = true;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(tmp, path)?;
        created = false;
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() && created {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn sanitize_name(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > 96 {
        return None;
    }
    let valid = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    valid.then(|| format!("{name}.bin"))
}

fn resolve_cache_dir_from(xdg_cache: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_cache.filter(|p| p.is_absolute()) {
        return Some(xdg.join("jwm").join("celestial-shaders"));
    }
    home.filter(|p| p.is_absolute())
        .map(|h| h.join(".cache").join("jwm").join("celestial-shaders"))
}

#[cfg(test)]
fn default_cache_dir() -> Option<PathBuf> {
    // Keep unit tests isolated from host cache directories.
    None
}

#[cfg(not(test))]
fn default_cache_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_cache_dir_from(xdg.as_deref(), home.as_deref())
}

unsafe fn driver_fingerprint(gl: &glow::Context, is_gles: bool) -> u64 {
    unsafe {
        let vendor = gl.get_parameter_string(glow::VENDOR);
        let renderer = gl.get_parameter_string(glow::RENDERER);
        let version = gl.get_parameter_string(glow::VERSION);
        let dialect: &[u8] = if is_gles { b"gles300" } else { b"gl330" };
        fnv1a_64(&[
            dialect,
            vendor.as_bytes(),
            renderer.as_bytes(),
            version.as_bytes(),
        ])
    }
}

unsafe fn supports_program_binary(gl: &glow::Context) -> bool {
    unsafe {
        for _ in 0..4 {
            if gl.get_error() == glow::NO_ERROR {
                break;
            }
        }
        let formats = gl.get_parameter_i32(glow::NUM_PROGRAM_BINARY_FORMATS);
        let err = gl.get_error();
        err == glow::NO_ERROR && formats > 0
    }
}

/// Load a previously compiled GL program binary from disk when valid for the
/// current driver and shader sources, or compile from source and persist it.
///
/// # Safety
/// `gl` must refer to the current GL 3.3 or GLES 3.0+ context.
pub(crate) unsafe fn create_or_load_program(
    gl: &glow::Context,
    name: &str,
    vs_src: &str,
    fs_src: &str,
) -> Result<glow::Program, String> {
    unsafe {
        let dir = default_cache_dir();
        create_or_load_program_in(gl, dir.as_deref(), name, vs_src, fs_src).map(|(p, _)| p)
    }
}

/// Variant with an explicit cache directory (also exercised directly by tests).
/// Returns `(program, loaded_from_disk_cache)`.
///
/// # Safety
/// `gl` must refer to the current GL 3.3 or GLES 3.0+ context.
pub(crate) unsafe fn create_or_load_program_in(
    gl: &glow::Context,
    cache_dir: Option<&Path>,
    name: &str,
    vs_src: &str,
    fs_src: &str,
) -> Result<(glow::Program, bool), String> {
    unsafe {
        let binary_supported = cache_dir.is_some() && supports_program_binary(gl);
        let entry_path = if binary_supported {
            cache_dir
                .zip(sanitize_name(name))
                .map(|(dir, file)| dir.join(file))
        } else {
            None
        };

        let is_gles = gl.get_parameter_string(glow::VERSION).contains("OpenGL ES");
        let prepared_vs = gl_material::prepare_source(vs_src, is_gles);
        let prepared_fs = gl_material::prepare_source(fs_src, is_gles);
        let driver_hash = if entry_path.is_some() {
            driver_fingerprint(gl, is_gles)
        } else {
            0
        };
        let vert_hash = fnv1a_64(&[prepared_vs.as_bytes()]);
        let frag_hash = fnv1a_64(&[prepared_fs.as_bytes()]);

        if let Some(path) = entry_path.as_deref()
            && let Ok(bytes) = read_cache_file(path)
        {
            if let Some((format, payload)) =
                decode_binary(&bytes, driver_hash, vert_hash, frag_hash)
            {
                if let Ok(program) = gl.create_program() {
                    let binary = glow::ProgramBinary {
                        format,
                        buffer: payload.to_vec(),
                    };
                    gl.program_binary(program, &binary);
                    let linked = gl.get_program_link_status(program);
                    let gl_err = gl.get_error();
                    if linked && gl_err == glow::NO_ERROR {
                        CACHE_HITS.fetch_add(1, Ordering::Relaxed);
                        log::debug!("celestial shader cache hit: {name}");
                        return Ok((program, true));
                    }
                    gl.delete_program(program);
                }
            }
            // Stale, mismatched or driver-rejected binary: clean up and recompile.
            let _ = fs::remove_file(path);
        }

        CACHE_MISSES.fetch_add(1, Ordering::Relaxed);
        let program = gl_material::create_program(gl, vs_src, fs_src)?;

        if let Some(path) = entry_path.as_deref() {
            if let Some(binary) = gl.get_program_binary(program) {
                // Drain any driver error from binary extraction without failing compile.
                let _ = gl.get_error();
                if let Some(encoded) = encode_binary(
                    driver_hash,
                    vert_hash,
                    frag_hash,
                    binary.format,
                    &binary.buffer,
                ) && atomic_write_cache_file(path, &encoded).is_ok()
                {
                    CACHE_WRITES.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        Ok((program, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;

    #[test]
    fn envelope_binds_driver_fingerprint_and_both_sources() {
        let encoded = encode_binary(101, 202, 303, 7, b"compiled-binary").unwrap();
        assert_eq!(
            decode_binary(&encoded, 101, 202, 303),
            Some((7, b"compiled-binary".as_slice()))
        );
        // Driver change invalidates cached binary.
        assert_eq!(decode_binary(&encoded, 102, 202, 303), None);
        // Either source change invalidates cached binary.
        assert_eq!(decode_binary(&encoded, 101, 203, 303), None);
        assert_eq!(decode_binary(&encoded, 101, 202, 304), None);
    }

    #[test]
    fn envelope_rejects_empty_truncated_and_future_versions() {
        assert!(encode_binary(1, 2, 3, 4, b"").is_none());
        let mut encoded = encode_binary(1, 2, 3, 4, b"bin").unwrap();
        encoded[4..8].copy_from_slice(&(VERSION + 1).to_le_bytes());
        assert_eq!(decode_binary(&encoded, 1, 2, 3), None);

        encoded[4..8].copy_from_slice(&VERSION.to_le_bytes());
        encoded.truncate(HEADER_BYTES);
        assert_eq!(decode_binary(&encoded, 1, 2, 3), None);
    }

    #[test]
    fn atomic_write_is_private_and_never_follows_destination_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::write(&victim, b"untouched").unwrap();
        let target = dir.path().join("astronomy.bin");
        std::os::unix::fs::symlink(&victim, &target).unwrap();

        let payload = encode_binary(1, 2, 3, 4, b"payload").unwrap();
        atomic_write_cache_file(&target, &payload).unwrap();

        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
        let meta = fs::symlink_metadata(&target).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(read_cache_file(&target).unwrap(), payload);
    }

    #[test]
    fn read_rejects_symlinks_fifos_and_oversized_entries() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::write(&real, b"abc").unwrap();
        let link = dir.path().join("link.bin");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_cache_file(&link).is_err());

        let fifo = dir.path().join("fifo.bin");
        let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(
            read_cache_file(&fifo).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let oversized = dir.path().join("huge.bin");
        fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_SHADER_CACHE_BYTES + 1)
            .unwrap();
        assert_eq!(
            read_cache_file(&oversized).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn name_sanitization_and_cache_dir_resolution_are_bounded() {
        assert_eq!(
            sanitize_name("celestial_solar-system_v1"),
            Some("celestial_solar-system_v1.bin".to_string())
        );
        assert_eq!(sanitize_name("../escape"), None);
        assert_eq!(sanitize_name("a/b"), None);
        assert_eq!(sanitize_name(""), None);

        assert_eq!(
            resolve_cache_dir_from(Some(Path::new("/var/cache/u")), Some(Path::new("/home/u"))),
            Some(PathBuf::from("/var/cache/u/jwm/celestial-shaders"))
        );
        assert_eq!(
            resolve_cache_dir_from(Some(Path::new("relative")), Some(Path::new("/home/u"))),
            Some(PathBuf::from("/home/u/.cache/jwm/celestial-shaders"))
        );
        assert_eq!(resolve_cache_dir_from(None, Some(Path::new("rel"))), None);
    }

    #[test]
    fn fnv1a_is_deterministic_and_distinguishes_part_boundaries() {
        assert_eq!(fnv1a_64(&[b"ab", b"c"]), fnv1a_64(&[b"ab", b"c"]));
        assert_ne!(fnv1a_64(&[b"ab", b"c"]), fnv1a_64(&[b"a", b"bc"]));
    }
}
