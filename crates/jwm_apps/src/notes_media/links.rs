//! Explicit local media links, resolved under the current document's directory.
use super::{MediaPreview, kind};
use crate::notes_scope::{NotebookScope, descriptor_path};
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag};
use std::{
    fs::OpenOptions,
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
};

/// Return an authored Markdown link at this UTF-8 byte caret position.
/// CommonMark handles code spans, fenced/indented code and HTML blocks.
pub(crate) fn target(text: &str, cursor: usize) -> Option<PathBuf> {
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    for (event, range) in Parser::new_ext(text, options).into_offset_iter() {
        if range.start > cursor {
            break;
        }
        if range.start <= cursor
            && cursor <= range.end
            && let Event::Start(
                Tag::Link {
                    link_type,
                    dest_url,
                    ..
                }
                | Tag::Image {
                    link_type,
                    dest_url,
                    ..
                },
            ) = event
            && matches!(
                link_type,
                LinkType::Inline | LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut
            )
            && let Some(decoded) = percent_decode(&dest_url)
            && let Some(relative) = safe_relative(&decoded)
            && kind(&relative).is_some()
        {
            return Some(relative);
        }
    }
    None
}

fn percent_decode(text: &str) -> Option<String> {
    let mut result = Vec::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = char::from(*bytes.get(index + 1)?).to_digit(16)?;
            let low = char::from(*bytes.get(index + 2)?).to_digit(16)?;
            result.push((high * 16 + low) as u8);
            index += 3;
        } else {
            result.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(result).ok()
}

fn safe_relative(text: &str) -> Option<PathBuf> {
    if text.is_empty()
        || text
            .chars()
            .any(|c| c.is_control() || matches!(c, ':' | '\\' | '?' | '#'))
        || text.starts_with('/')
    {
        return None;
    }
    let path = Path::new(text.strip_prefix("./").unwrap_or(text));
    let mut relative = PathBuf::new();
    for component in path.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        if name.to_string_lossy().starts_with('.') {
            return None;
        }
        relative.push(name);
    }
    (!relative.as_os_str().is_empty()).then_some(relative)
}

pub(crate) fn relative_image(destination: &str) -> Option<PathBuf> {
    safe_relative(&percent_decode(destination)?).filter(|path| crate::image_path(path))
}

pub(crate) fn open(document: &Path, relative: &Path) -> Result<MediaPreview, String> {
    MediaPreview::from_file(relative, open_file(document, relative)?)
}

/// Open each directory and the media file without following symbolic links.
/// Both embedded pictures and explicit media previews use this same boundary.
pub(crate) fn open_file(document: &Path, relative: &Path) -> Result<std::fs::File, String> {
    let text = relative.to_str().ok_or("媒体路径不是有效的 UTF-8。")?;
    let relative = safe_relative(text)
        .filter(|path| kind(path).is_some())
        .ok_or("请选择笔记目录内的普通媒体相对路径。")?;
    let parent = document
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let scope = NotebookScope::open(parent)?;
    let mut directory = scope.directory()?;
    let mut components = relative.components().peekable();
    while let Some(Component::Normal(name)) = components.next() {
        let last = components.peek().is_none();
        let mut options = OpenOptions::new();
        options.read(true).custom_flags(
            libc::O_NOFOLLOW | libc::O_NONBLOCK | if last { 0 } else { libc::O_DIRECTORY },
        );
        let file = options
            .open(descriptor_path(&directory).join(name))
            .map_err(|error| format!("无法打开笔记中的本地媒体：{error}"))?;
        if last {
            scope.verify()?;
            return Ok(file);
        }
        directory = file;
    }
    Err("媒体链接没有文件名。".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authored_links_support_unicode_spaces_images_and_reference_definitions() {
        for (source, needle, expected) in [
            (
                "before [语音](audio/中文%20录音.M4A) after",
                "语音",
                "audio/中文 录音.M4A",
            ),
            ("![图片](<./photos/新 图.png>)", "图片", "photos/新 图.png"),
            (
                "[视频][clip]\n\n[clip]: films/intro.mp4",
                "视频",
                "films/intro.mp4",
            ),
            ("[听](%E5%BD%95%E9%9F%B3.wav)", "听", "录音.wav"),
        ] {
            assert_eq!(
                target(source, source.find(needle).unwrap()),
                Some(PathBuf::from(expected))
            );
        }
        let source = "[听](voice.wav) 普通文字";
        assert!(target(source, source.find("普通").unwrap()).is_none());
        assert!(target(source, source.len() + 1).is_none());
        assert!(target("中[听](voice.wav)", 1).is_none());
    }

    #[test]
    fn examples_protocols_traversal_and_hidden_paths_do_not_resolve() {
        for source in [
            "`[听](voice.wav)`",
            "```md\n[听](voice.wav)\n```",
            "    [听](voice.wav)",
            "---\nlink: '[听](voice.wav)'\n---\nbody",
            "<pre>\n[听](voice.wav)\n</pre>",
        ] {
            assert!(
                target(source, source.find("听").unwrap()).is_none(),
                "{source}"
            );
        }
        for destination in [
            "https://example.org/voice.wav",
            "file:voice.wav",
            "data:voice.wav",
            "//host/voice.wav",
            "/voice.wav",
            "../voice.wav",
            "audio/../voice.wav",
            "%2e%2e/voice.wav",
            "audio/%2eprivate/voice.wav",
            ".hidden/voice.wav",
            ".voice.wav",
            "audio%5cvoice.wav",
            "voice.wav%00",
            "voice.wav?token=x",
            "voice.wav#section",
            "voice%ZZ.wav",
            "%ff.wav",
            "component.ts",
            "stream.m3u8",
        ] {
            let source = format!("[听](<{destination}>)");
            assert!(
                target(&source, source.find("听").unwrap()).is_none(),
                "{destination}"
            );
        }
    }

    #[test]
    fn opened_links_remain_pinned_and_reject_symlinked_components() {
        use std::{fs, os::unix::fs::symlink};
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("jwm-media-links-{}-{unique}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        fs::create_dir(root.join("media")).unwrap();
        fs::write(root.join("note.md"), "note").unwrap();
        fs::write(root.join("media/voice.wav"), "fixture").unwrap();
        symlink(root.join("media"), root.join("alias")).unwrap();
        symlink(root.join("media/voice.wav"), root.join("alias.wav")).unwrap();
        assert!(open(&root.join("note.md"), Path::new("alias/voice.wav")).is_err());
        assert!(open(&root.join("note.md"), Path::new("alias.wav")).is_err());
        assert!(open(&root.join("note.md"), Path::new("../voice.wav")).is_err());
        assert!(open(&root.join("note.md"), Path::new(".private/voice.wav")).is_err());
        // from_file pins before decoder work. Replacement is detected by verify.
        let preview = open(&root.join("note.md"), Path::new("media/voice.wav")).unwrap();
        let original = super::super::FileVersion::from(&preview.file.metadata().unwrap());
        fs::rename(root.join("media/voice.wav"), root.join("media/old.wav")).unwrap();
        fs::write(root.join("media/voice.wav"), "replacement").unwrap();
        assert_eq!(preview.file.metadata().unwrap().len(), original.byte_len());
        assert_ne!(
            super::super::FileVersion::from(&fs::metadata(root.join("media/voice.wav")).unwrap())
                .identity(),
            original.identity()
        );
    }
}
