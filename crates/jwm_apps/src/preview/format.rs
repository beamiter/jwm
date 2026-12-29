//! A single format decision drives editing, preview, and the command palette.
use jwm_content_core::text_formats;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Format {
    #[default]
    Markdown,
    Html,
    Jsx(&'static str),
    Checksums(&'static str, usize),
    Source(&'static str),
}

impl Format {
    pub(crate) fn detect(path: &Path) -> Self {
        let extension = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let name = path.file_name().unwrap_or_default();
        for (label, width) in [("MD5", 32), ("SHA1", 40), ("SHA256", 64), ("SHA512", 128)] {
            if extension.eq_ignore_ascii_case(label)
                || name.eq_ignore_ascii_case(format!("{label}SUMS"))
                || extension.eq_ignore_ascii_case(&format!("{label}sum"))
            {
                return Self::Checksums(label, width);
            }
        }
        match extension.to_ascii_lowercase().as_str() {
            "html" | "htm" | "xhtml" => Self::Html,
            "jsx" => Self::Jsx("jsx"),
            "tsx" => Self::Jsx("tsx"),
            "cts" | "mts" => Self::Source("ts"),
            "js" | "mjs" | "cjs" => Self::Source("js"),
            "json" | "jsonc" => Self::Source("json"),
            "pyi" => Self::Source("py"),
            _ => {
                if let Some(language) = text_formats::code_extension(path) {
                    Self::Source(language)
                } else if text_formats::supports_code(path) || text_formats::supports_log(path) {
                    Self::Source("text")
                } else {
                    // Existing plain text notes also support Markdown preview.
                    Self::Markdown
                }
            }
        }
    }

    pub(crate) fn language(self) -> Option<&'static str> {
        match self {
            Self::Markdown => None,
            Self::Html => Some("html"),
            Self::Jsx(language) | Self::Source(language) => Some(language),
            Self::Checksums("MD5", _) => Some("md5"),
            Self::Checksums(..) => Some("text"),
        }
    }

    pub(crate) fn checksum_entry(self, line: &str) -> Option<(&str, &str)> {
        match self {
            Self::Checksums(label, width) => entry(line, label, width),
            _ => None,
        }
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Markdown => "Markdown",
            Self::Html => "HTML",
            Self::Jsx("tsx") => "TSX",
            Self::Jsx(_) => "JSX",
            Self::Checksums(label, _) => label,
            Self::Source("ts") => "TypeScript",
            Self::Source("js") => "JavaScript",
            Self::Source("json") => "JSON",
            Self::Source("text") => "文本",
            Self::Source(language) => language,
        }
    }

    pub(crate) fn command(self) -> &'static str {
        match self {
            Self::Markdown => "切换 Markdown 预览",
            Self::Html => "切换 HTML 静态预览",
            Self::Jsx("tsx") => "切换 TSX 静态预览",
            Self::Jsx(_) => "切换 JSX 静态预览",
            Self::Checksums("MD5", _) => "切换 MD5 清单预览",
            Self::Checksums(..) => "切换 SHA 校验和清单预览",
            Self::Source(_) => "切换源码预览",
        }
    }

    pub(super) fn render(self, source: &str) -> String {
        if source.len() > super::MAX_PREVIEW_BYTES {
            return "预览限于 256 KiB；源文件仍可编辑和保存。".into();
        }
        match self {
            Self::Markdown => super::markup(source),
            Self::Html => super::html::markup(source),
            Self::Jsx(_) => super::tsx::markup(source),
            Self::Checksums(label, width) => checksums(source, label, width),
            Self::Source(language) => super::code_markup(source, language),
        }
    }
}

// This is a manifest reader. Never interpret a filename as a path to open.
fn entry<'a>(line: &'a str, label: &str, width: usize) -> Option<(&'a str, &'a str)> {
    let is_digest = |s: &str| s.len() == width && s.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some((algorithm, rest)) = line.split_once(" (")
        && algorithm.eq_ignore_ascii_case(label)
        && let Some((name, digest)) = rest.rsplit_once(") = ")
        && !name.is_empty()
        && is_digest(digest)
    {
        return Some((name, digest));
    }
    let line = line.strip_prefix('\\').unwrap_or(line);
    let (digest, rest) = line.split_at_checked(width)?;
    if !is_digest(digest) {
        return None;
    }
    if rest.is_empty() {
        return Some(("未指定文件", digest));
    }
    let name = rest
        .strip_prefix("  ")
        .or_else(|| rest.strip_prefix(" *"))
        .or_else(|| rest.strip_prefix([' ', '\t']))?;
    (!name.is_empty()).then_some((name, digest))
}

fn checksums(source: &str, algorithm: &str, width: usize) -> String {
    use gio::glib::markup_escape_text as escape;
    use std::fmt::Write;
    let (mut valid, mut invalid) = (0, 0);
    let mut body = String::new();
    for (index, line) in source.lines().enumerate() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if valid + invalid == 1024 {
            body.push_str("\n仅显示前 1024 条记录。");
            break;
        }
        if let Some((name, digest)) = entry(line, algorithm, width) {
            valid += 1;
            let _ = writeln!(body, "\n<b>{}</b>\n<tt>{digest}</tt>", escape(name));
        } else {
            invalid += 1;
            let _ = writeln!(
                body,
                "\n<b>第 {} 行 · 格式错误</b>\n<tt>{}</tt>",
                index + 1,
                escape(line)
            );
        }
    }
    format!(
        "<big><b>{algorithm} 清单</b></big>\n{valid} 条格式正确 · {invalid} 条格式错误\n<small>只检查格式，未读取或核验目标文件。</small>\n{body}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_select_the_matching_editor_and_preview() {
        for (name, title) in [
            ("file.MD5", "MD5"),
            ("MD5SUMS", "MD5"),
            ("file.sha256sum", "SHA256"),
            ("demo.HtM", "HTML"),
            ("index.XHTML", "HTML"),
            ("widget.canvas.TSX", "TSX"),
            ("component.jsx", "JSX"),
            ("types.d.ts", "TypeScript"),
            ("code.mts", "TypeScript"),
            ("data.json", "JSON"),
            ("notes.TXT", "Markdown"),
            ("hello.md", "Markdown"),
        ] {
            assert_eq!(Format::detect(Path::new(name)).title(), title, "{name}");
        }
    }

    #[test]
    fn manifest_previews_names_as_text_and_reports_invalid_rows() {
        let digest = "A01c".repeat(8);
        let input = format!(
            "# comment\n{digest} *image.png\nMD5 (文件<&>) = {digest}\r\n{digest}\n{digest}bad\n<script>bad</script>\n"
        );
        let markup = Format::detect(Path::new("list.MD5")).render(&input);
        let (_, text, _) = pango::parse_markup(&markup, '\0').unwrap();
        for expected in [
            "3 条格式正确",
            "2 条格式错误",
            "image.png",
            "文件<&>",
            "第 5 行",
            "<script>bad</script>",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!markup.contains("<script>"));
        assert!(entry(&"中".repeat(32), "MD5", 32).is_none());
    }
}
