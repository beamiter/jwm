//! Local, opt-in clipboard transformations. URL parsing is only for validation
//! and the host label. Re-serializing the parsed URL would change unrelated
//! escapes, empty query fields, explicit ports and path spelling.
use super::{ClipboardPreview, detail_text, web_link};
use crate::backend::api::{ClipboardAction, PickerDetail};

pub(super) struct Link {
    host: String,
    https: bool,
    cleaned: Option<String>,
    removed: usize,
    protected: bool,
}

pub(super) fn authority(text: &str) -> Option<&str> {
    text.trim()
        .split_once("://")?
        .1
        .split(['/', '?', '#'])
        .next()
}

impl Link {
    pub(super) fn parse(text: &str) -> Option<Self> {
        // Bound per-selection work and avoid URL parser repairs of ambiguous
        // backslashes and credentials. Long links remain ordinary copies.
        if text.len() > 8192 || !web_link(text) || text.contains(super::directional_control) {
            return None;
        }
        let raw = text.trim();
        let authority = authority(raw)?;
        if raw.contains('\\') || authority.contains('@') || authority.ends_with(':') {
            return None;
        }
        let url = url::Url::parse(raw).ok()?;
        let host = url.host_str()?;
        if host.len() > 253 || host.is_empty() || host.contains('%') {
            return None;
        }
        let mut result = Self {
            host: host.into(),
            https: url.scheme() == "https",
            cleaned: None,
            removed: 0,
            protected: false,
        };
        let (before, fragment) = raw.split_at(raw.find('#').unwrap_or(raw.len()));
        // Check decoded names in the query and in OAuth-style fragments.
        // A recognized credential suppresses both cleaning and the extra
        // preview. Retained fields themselves always come from the raw text.
        // A fragment may be a bare parameter list, a query, or an app
        // route with its own query. Inspect each part without rewriting it.
        let private_fragment = fragment.strip_prefix('#').is_some_and(|fragment| {
            fragment.split(['?', ';']).any(|part| {
                url::form_urlencoded::parse(part.as_bytes()).any(|(key, _)| protected(&key))
            })
        });
        if private_fragment
            || url.query_pairs().any(|(key, _)| protected(&key))
            || url.query().is_some_and(|query| query.contains(';'))
        {
            result.protected = true;
            return Some(result);
        }
        let Some((base, query)) = before.split_once('?') else {
            return Some(result);
        };
        let mut retained = Vec::new();
        for field in query.split('&') {
            let name = field.split_once('=').map_or(field, |(key, _)| key);
            if tracking(name) {
                result.removed += 1;
            } else {
                retained.push(field);
            }
        }
        if result.removed > 0 {
            let mut clean = base.to_owned();
            if !retained.is_empty() {
                clean.push('?');
                clean.push_str(&retained.join("&"));
            }
            clean.push_str(fragment);
            result.cleaned = Some(clean);
        }
        Some(result)
    }

    pub(super) fn copy(self, action: ClipboardAction) -> Option<String> {
        match action {
            ClipboardAction::CleanLink => self.cleaned,
            ClipboardAction::Host => Some(self.host),
            _ => None,
        }
    }

    pub(super) fn detail(self, id: u64, text: &str, start: usize, caption: String) -> PickerDetail {
        let clean = self.cleaned.is_some().then(|| {
            let label = if self.removed == 1 {
                "Remove 1 tracker".to_owned()
            } else {
                format!("Remove {} trackers", self.removed)
            };
            (ClipboardAction::CleanLink, label)
        });
        let original = if self.protected {
            "Parameters hidden in preview".to_owned()
        } else {
            detail_text(text.get(start..).unwrap_or(text), start > 0)
        };
        PickerDetail {
            category: if self.https {
                "HTTPS link"
            } else {
                "HTTP link"
            },
            title: self.host.clone(),
            body: original,
            caption,
            clipboard: Some(Box::new(ClipboardPreview {
                id,
                swatch: None,
                order: None,
                cleaned_link: self.cleaned.as_deref().map(|text| detail_text(text, false)),
                actions: [clean, Some((ClipboardAction::Host, self.host)), None],
                shortcuts: [true; 3],
            })),
        }
    }
}

fn protected(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("x-amz-")
        || name.starts_with("x-goog-")
        || matches!(
            name.as_str(),
            "sig"
                | "signature"
                | "signed"
                | "hmac"
                | "token"
                | "access_token"
                | "id_token"
                | "refresh_token"
                | "oauth_signature"
                | "auth"
                | "key"
                | "api_key"
                | "apikey"
                | "password"
                | "code"
                | "state"
                | "expires"
                | "policy"
                | "key-pair-id"
        )
}

fn tracking(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "utm_source"
            | "utm_medium"
            | "utm_campaign"
            | "utm_term"
            | "utm_content"
            | "utm_id"
            | "utm_source_platform"
            | "utm_creative_format"
            | "utm_marketing_tactic"
            | "gclid"
            | "dclid"
            | "fbclid"
            | "msclkid"
            | "mc_cid"
            | "mc_eid"
    )
}

#[cfg(test)]
mod tests {
    use super::super::{ClipboardHistory, variant};
    use super::*;
    use ClipboardAction::{CleanLink, Host};

    #[test]
    fn cleaning_splices_raw_query_fields_without_reserializing_the_url() {
        let raw = "  HTTPS://Example.org:443/a/../文%2fb?x=%2B&utm_medium=m&x=1+2&&GCLID=z&ref=abc&flag#q?utm_id=1  ";
        let cleaned = "HTTPS://Example.org:443/a/../文%2fb?x=%2B&x=1+2&&ref=abc&flag#q?utm_id=1";
        assert_eq!(variant(raw, CleanLink).as_deref(), Some(cleaned));
        assert_eq!(variant(raw, Host).as_deref(), Some("example.org"));
        assert_eq!(variant(cleaned, CleanLink), None);
        let detail = Link::parse(raw).unwrap().detail(3, raw, 0, String::new());
        assert_eq!(detail.body, raw);
        let preview = detail.clipboard.unwrap();
        assert_eq!(preview.id, 3);
        assert_eq!(preview.cleaned_link.as_deref(), Some(cleaned));
        assert_eq!(
            preview.actions[0],
            Some((CleanLink, "Remove 2 trackers".into()))
        );
        assert_eq!(preview.actions[1], Some((Host, "example.org".into())));
        assert_eq!(preview.actions[2], None);
        assert_eq!(
            variant("http://a?fbclid=x&utm_source=app#section", CleanLink).as_deref(),
            Some("http://a#section")
        );
    }

    #[test]
    fn host_uses_the_parsed_name_and_cleaning_only_matches_known_keys() {
        for (url, host) in [
            ("http://[::1]:8080/x?utm_custom=x", "[::1]"),
            (
                "https://Bücher.example/?a=utm_source",
                "xn--bcher-kva.example",
            ),
            ("https://example.com/path@home#?fbclid=123", "example.com"),
            (
                "http://localhost:8888/?utm%5Fsource=x&ref=mail",
                "localhost",
            ),
        ] {
            assert_eq!(variant(url, Host).as_deref(), Some(host));
            assert_eq!(variant(url, CleanLink), None);
        }
    }

    #[test]
    fn protected_queries_hide_values_and_offer_only_the_host() {
        for field in [
            "Si%67",
            "X-Amz-Signature",
            "X-Goog-Date",
            "access_token",
            "key",
            "one;two",
        ] {
            let raw = format!("https://example.org/?utm_id=8&{field}=private");
            assert_eq!(variant(&raw, CleanLink), None);
            let detail = Link::parse(&raw).unwrap().detail(4, &raw, 0, String::new());
            assert!(!detail.body.contains("private"));
            let actions = detail.clipboard.unwrap().actions;
            assert!(actions[0].is_none());
            assert_eq!(actions[1], Some((Host, "example.org".into())));
            assert!(actions[2].is_none());
        }
    }

    #[test]
    fn clipped_utf8_previews_never_truncate_the_offered_link() {
        let path = "路径%2F".repeat(225);
        let raw = format!("https://example.org/{path}?utm_source=app&x=%26%3D#尾");
        let expected = format!("https://example.org/{path}?x=%26%3D#尾");
        let detail = Link::parse(&raw).unwrap().detail(5, &raw, 0, String::new());
        let clean = detail.clipboard.unwrap().cleaned_link.unwrap();
        for snippet in [&detail.body, &clean] {
            assert!(snippet.ends_with('…'));
            assert!(snippet.chars().count() <= 512);
        }
        assert_eq!(variant(&raw, CleanLink), Some(expected));
    }

    #[test]
    fn sensitive_fragment_queries_hide_values_and_disable_cleaning() {
        for fragment in [
            "#access_token=private",
            "#?token=private",
            "#/reset?token=private",
            "#/reset?lang=en&%74oken=private",
        ] {
            let raw = format!("https://example.org/?utm_id=1{fragment}");
            assert_eq!(variant(&raw, CleanLink), None);
            let detail = Link::parse(&raw).unwrap().detail(5, &raw, 0, String::new());
            assert!(!detail.body.contains("private"));
            let preview = detail.clipboard.unwrap();
            assert!(preview.cleaned_link.is_none());
            assert!(preview.actions[0].is_none());
            assert_eq!(preview.actions[1], Some((Host, "example.org".into())));
        }
        let ordinary = "https://example.org/?utm_id=1#/notes?line=12%2F3";
        assert_eq!(
            variant(ordinary, CleanLink).as_deref(),
            Some("https://example.org/#/notes?line=12%2F3")
        );
    }

    #[test]
    fn ambiguous_or_credentialed_addresses_do_not_offer_actions() {
        for text in [
            "https://",
            "http:///foo",
            "https://example.org/path\u{202e}hidden",
            "https://example.org/path\0suffix",
            "https://example.org/\tinside",
            "https://example.org:",
            "https://example.org:65536",
            "https://name:password@example.org/",
            "https://host\\@example.org/",
            "https://example.org/\nhttps://example.com/",
            "ftp://example.org",
            "See https://example.org/",
        ] {
            assert!(Link::parse(text).is_none(), "{text}");
        }
        assert!(Link::parse(&format!("https://example.org/{}", "x".repeat(8193))).is_none());
        let mut history = ClipboardHistory::default();
        history.record("https://user:password@example.org/?utm_campaign=launch", 1);
        let detail = history.detail(history.entries[0].id, 0).unwrap();
        assert!(detail.clipboard.is_none());
        assert!(!detail.body.contains("password"));
    }
}
