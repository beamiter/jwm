use std::{fmt::Write, os::unix::ffi::OsStrExt, path::Path};

// Both remote transports can carry ASCII through all of their argument
// boundaries. A trailing dot keeps command substitution from stripping
// newlines from the decoded path.
pub(super) const DECODE_PATH: &str = r#"
path=$(LC_ALL=C printf "%b." "$1") || exit 1
path=${path%.}
"#;

pub(super) const ENTER_DIRECTORY: &str = r#"
cd -P "$path" || exit 1
exec "${SHELL:-/bin/sh}" -i
"#;

pub(super) fn encoded_path(path: &Path) -> Result<String, String> {
    let bytes = path.as_os_str().as_bytes();
    if !path.is_absolute() || bytes.contains(&0) {
        return Err("远程路径必须为绝对路径。".into());
    }
    let mut encoded = String::with_capacity(bytes.len() * 5);
    for byte in bytes {
        let _ = write!(encoded, "\\0{byte:03o}");
    }
    Ok(encoded)
}
