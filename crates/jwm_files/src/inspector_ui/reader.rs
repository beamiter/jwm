//! All detail I/O, decoding and excerpt preparation run off the GTK loop.
use super::{DetailPayload, PreviewResult};
use jwm_file_core::{
    Cancellation, DirectoryHandle, FileIdentity, FileKind, PreviewSize, archive_output_name,
    decode_preview_image, display_native_name, read_archive_preview,
};
use std::{ffi::OsStr, path::Path};

const MAX_SNIPPET_LINES: usize = 12;
const MAX_SNIPPET_CHARS: usize = 900;
const MAX_LINE_CHARS: usize = 120;
const MAX_ARCHIVE_ITEMS: usize = 8;

fn truncate_snippet(text: &str) -> (String, usize, bool) {
    let lines = text.lines().count();
    let mut clipped = lines > MAX_SNIPPET_LINES;
    let mut remaining = MAX_SNIPPET_CHARS;
    let mut out = String::new();
    for (index, line) in text.lines().take(MAX_SNIPPET_LINES).enumerate() {
        if index != 0 {
            if remaining == 0 {
                clipped = true;
                break;
            }
            out.push('\n');
            remaining -= 1;
        }
        let mut chars = line.chars();
        for ch in chars.by_ref().take(MAX_LINE_CHARS.min(remaining)) {
            out.push(ch);
            remaining -= 1;
        }
        clipped |= chars.next().is_some();
    }
    (out, lines, clipped)
}

fn regular_preview(
    parent: &DirectoryHandle,
    folder: &Path,
    path: &Path,
    name: &OsStr,
    identity: FileIdentity,
    cancel: &Cancellation,
) -> PreviewResult {
    if let Some(format) = crate::preview_ui::image_format(path) {
        return match parent
            .open_preview_source(folder, name, identity, cancel)
            .and_then(|source| source.read_image_bytes(cancel))
            .and_then(|bytes| {
                decode_preview_image(
                    &bytes,
                    format,
                    PreviewSize::Fit {
                        width: 260,
                        height: 180,
                    },
                    cancel,
                )
            }) {
            Ok(decoded) => PreviewResult::Image {
                width: decoded.image.width,
                height: decoded.image.height,
                source_width: decoded.source_width,
                source_height: decoded.source_height,
                rgba: decoded.image.rgba,
                format,
            },
            Err(_) => PreviewResult::None,
        };
    }
    if archive_output_name(name).is_some() {
        return match read_archive_preview(parent, folder, name, identity, cancel) {
            Ok(archive) => {
                let sample = archive
                    .entries
                    .iter()
                    .take(MAX_ARCHIVE_ITEMS)
                    .map(|entry| {
                        let mut chars = entry.name.chars();
                        let mut label: String = chars.by_ref().take(MAX_LINE_CHARS).collect();
                        if chars.next().is_some() {
                            label.push('…');
                        }
                        label
                    })
                    .collect();
                PreviewResult::Archive {
                    format: archive.format,
                    entries: archive.total_entries,
                    uncompressed: archive.total_bytes,
                    truncated: archive.truncated,
                    sample,
                    encrypted: archive.encrypted,
                }
            }
            Err(_) => PreviewResult::Unavailable("无法读取归档摘要"),
        };
    }
    match parent.read_text_preview(folder, name, identity, cancel) {
        Ok(text) => {
            let (snippet, lines, clipped) = truncate_snippet(&text.text);
            if snippet.trim().is_empty() {
                PreviewResult::None
            } else {
                PreviewResult::Text {
                    snippet,
                    lines,
                    truncated: text.truncated || clipped,
                }
            }
        }
        Err(_) => PreviewResult::None,
    }
}

pub(super) fn load_detail_in_background(
    parent: &DirectoryHandle,
    folder: &Path,
    path: &Path,
    name: &OsStr,
    kind: FileKind,
    identity: FileIdentity,
    cancel: &Cancellation,
) -> Option<DetailPayload> {
    cancel.check().ok()?;
    // Archive parsing and image decoding can outlive a rapid replacement.
    // Only publish details observed on the same entry before and after.
    let before = parent.observe_namespace_child(name).ok()??;
    if before.metadata.file != identity {
        return None;
    }
    let preview = if kind == FileKind::Regular {
        regular_preview(parent, folder, path, name, identity, cancel)
    } else {
        PreviewResult::None
    };
    let details = parent
        .listed_details(folder, name, identity, kind, cancel)
        .ok()?;
    if details.observation != before {
        return None;
    }
    let preview = match (kind, details.children) {
        (FileKind::Directory, Some(counts)) => PreviewResult::Directory(counts),
        (FileKind::Directory, None) => PreviewResult::Unavailable("无法读取目录内容"),
        _ => preview,
    };
    Some(DetailPayload {
        mode: before.mode & 0o7777,
        allocated: details.allocated_bytes,
        links: (kind == FileKind::Regular && before.links > 1).then_some(before.links),
        symlink_target: details.symlink_target.as_deref().map(display_native_name),
        preview,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_limits_count_characters_and_signal_clipping_even_on_one_long_line() {
        let long = "图".repeat(MAX_LINE_CHARS + 1);
        assert_eq!(
            truncate_snippet(&long),
            ("图".repeat(MAX_LINE_CHARS), 1, true)
        );
        let lines = ("文".repeat(90) + "\n").repeat(11);
        let (snippet, count, clipped) = truncate_snippet(&lines);
        assert_eq!(snippet.chars().count(), MAX_SNIPPET_CHARS);
        assert_eq!(count, 11);
        assert!(clipped);
        assert_eq!(
            truncate_snippet("A\r\n短文\r\n"),
            ("A\n短文".into(), 2, false)
        );
    }
}
