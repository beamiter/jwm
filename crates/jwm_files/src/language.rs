//! Resolve GTK language preferences once per window.
use jwm_file_core::FileKind;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Language {
    Chinese,
    English,
}

impl Language {
    fn from_preferences<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        for name in names {
            let code = name.split(['_', '-', '.', '@']).next().unwrap_or_default();
            if code.eq_ignore_ascii_case("zh") {
                return Self::Chinese;
            }
            if code.eq_ignore_ascii_case("en") {
                return Self::English;
            }
        }
        // Keep the rest of Files' default when GTK has no language preference.
        Self::Chinese
    }

    pub(super) fn text(self, zh: &'static str, en: &'static str) -> &'static str {
        match self {
            Self::Chinese => zh,
            Self::English => en,
        }
    }

    pub(super) fn size_text(self, bytes: u64) -> String {
        // Gtk's preferred language may differ from GLib's LC_MESSAGES,
        // especially under C.UTF-8. Match the rest of the panel for bytes.
        match (self, bytes) {
            (_, 1024..) => crate::transfer_progress::format_bytes(bytes).to_string(),
            (Self::Chinese, _) => format!("{bytes} 字节"),
            (Self::English, 1) => "1 byte".into(),
            (Self::English, _) => format!("{bytes} bytes"),
        }
    }
    pub(super) fn current() -> Self {
        Self::from_preferences(
            gtk4::glib::language_names()
                .iter()
                .map(|name| name.as_str()),
        )
    }

    pub(super) fn exact_size(self, bytes: u64) -> String {
        let compact = self.size_text(bytes);
        match (self, bytes) {
            (_, ..1024) => compact,
            (Self::Chinese, _) => format!("{compact}（{bytes} 字节）"),
            (Self::English, _) => format!("{compact} ({bytes} bytes)"),
        }
    }

    pub(super) fn kind_count(self, kind: FileKind, count: u64) -> String {
        let (zh, en) = match kind {
            FileKind::Regular => ("文件", "file"),
            FileKind::Directory => ("文件夹", "folder"),
            FileKind::Symlink => ("链接", "link"),
            FileKind::Other => ("特殊文件", "special file"),
        };
        match self {
            Self::Chinese => format!("{count} 个{zh}"),
            Self::English if count == 1 => format!("1 {en}"),
            Self::English => format!("{count} {en}s"),
        }
    }

    pub(super) fn items(self, count: u64) -> String {
        match self {
            Self::Chinese => format!("{count} 项"),
            Self::English if count == 1 => "1 item".into(),
            Self::English => format!("{count} items"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolves_gtk_preferences_in_order_and_keeps_default_without_a_match() {
        let label = |names| Language::from_preferences(names).text("空间", "Storage");
        assert_eq!(label(["de", "EN-us", "zh_TW"]), "Storage");
        assert_eq!(label(["zh_CN.UTF-8", "en", "C"]), "空间");
        assert_eq!(label(["en_GB@var", "zh", "C"]), "Storage");
        assert_eq!(label(["C.UTF-8", "C", ""]), "空间");
        assert_eq!(Language::English.size_text(1), "1 byte");
        assert_eq!(Language::English.size_text(0), "0 bytes");
        assert_eq!(Language::Chinese.size_text(0), "0 字节");
        assert_eq!(Language::Chinese.size_text(1023), "1023 字节");
    }
}
