use crate::remote_location::{RemoteEntry, RemoteEntryKind};
use std::{ffi::OsStr, fmt::Write, os::unix::ffi::OsStrExt, path::Path};

pub(super) const SCRIPT: &str = include_str!("remote_rename.py");
pub(super) const RECEIPT_LIMIT: usize = 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Renamed,
    RenamedWithWarning(String),
    Rejected(String),
    Uncertain(String),
}

pub(super) fn arguments(
    source: &Path,
    target: &Path,
    expected: &RemoteEntry,
) -> Result<[String; 5], String> {
    let invalid = || "请选择同一远程目录下的有效新名称。".to_owned();
    let parent = source
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or_else(invalid)?;
    let target_name = target.file_name().ok_or_else(invalid)?;
    if target.parent() != Some(parent)
        || source.file_name() != Some(expected.name.as_os_str())
        || expected.name == target_name
        || [parent.as_os_str(), &expected.name, target_name]
            .into_iter()
            .any(|name| name.as_bytes().contains(&0))
    {
        return Err(invalid());
    }
    // The command transport never interprets a path as shell text.
    let encode = |name: &OsStr| hex(name.as_bytes());
    let kind = match expected.kind {
        RemoteEntryKind::File => "f",
        RemoteEntryKind::Directory => "d",
        RemoteEntryKind::Symlink => "l",
        RemoteEntryKind::Other => "o",
    };
    Ok([
        encode(parent.as_os_str()),
        encode(&expected.name),
        encode(target_name),
        kind.to_owned(),
        expected
            .size
            .map_or_else(|| "-".to_owned(), |size| size.to_string()),
    ])
}

pub(super) fn hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

pub(super) fn interpret(receipt: &[u8], diagnostic: Option<String>) -> Outcome {
    match receipt {
        b"renamed\n" => Outcome::Renamed,
        b"rejected:invalid\n" => Outcome::Rejected("新名称无效。".into()),
        b"rejected:unsupported\n" => Outcome::Rejected(
            "远程主机需要支持 Linux 原子无覆盖重命名，并提供带 ctypes 的 Python 3。".into(),
        ),
        b"rejected:conflict\n" => Outcome::Rejected("目标名称已被占用，原项目已保留。".into()),
        b"rejected:source-changed\n" => {
            Outcome::Rejected("所选项目已变化，请刷新目录后重试。".into())
        }
        b"rejected:namespace\n" => {
            Outcome::Rejected("无法确认所选的远程目录，请重新打开目录。".into())
        }
        b"rejected:permission\n" => Outcome::Rejected("没有在此远程目录重命名的权限。".into()),
        b"rejected:io\n" => {
            Outcome::Rejected(diagnostic.unwrap_or_else(|| "远程文件系统拒绝了重命名。".into()))
        }
        b"uncertain:destination-changed\n" => Outcome::Uncertain("重命名后的项目已变化。".into()),
        _ => Outcome::Uncertain(diagnostic.unwrap_or_else(|| "未收到完整的重命名回执。".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    #[test]
    fn rename_arguments_only_encode_exact_sibling_names() {
        let name = OsString::from_vec(b"-a%\xff\n".to_vec());
        let observed = RemoteEntry {
            name: name.clone(),
            kind: RemoteEntryKind::File,
            size: Some(5),
            modified: None,
        };
        let parent = Path::new("/p");
        let source = parent.join(name);
        assert_eq!(
            arguments(&source, &parent.join("b c"), &observed).unwrap(),
            ["2f70", "2d6125ff0a", "622063", "f", "5"]
        );
        assert!(arguments(&source, &source, &observed).is_err());
        assert!(arguments(&source, Path::new("/different/b"), &observed).is_err());
    }

    #[test]
    fn only_complete_receipts_confirm_rename_or_refusal() {
        assert_eq!(interpret(b"renamed\n", None), Outcome::Renamed);
        assert!(matches!(
            interpret(b"rejected:conflict\n", None),
            Outcome::Rejected(_)
        ));
        for receipt in [
            &b"renamed"[..],
            b"renamed\nextra",
            b"uncertain:destination-changed\n",
            b"",
        ] {
            assert!(matches!(interpret(receipt, None), Outcome::Uncertain(_)));
        }
    }
}
