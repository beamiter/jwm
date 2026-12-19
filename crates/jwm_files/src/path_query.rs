//! Literal, native-display-aware terms shared by local path selectors.
use gtk4::glib;
use jwm_file_core::{display_contains, display_native_name, fold_display_query};

pub(super) struct PathQuery {
    terms: Option<Vec<glib::GString>>,
}

impl PathQuery {
    /// Invalid or remote explicit file URIs match nothing. Valid local URIs
    /// are decoded losslessly and use the same casefolded substring matching.
    pub(super) fn new(query: &str) -> Self {
        Self::from_terms(query.split_whitespace())
    }

    pub(super) fn from_terms<'a>(terms: impl Iterator<Item = &'a str>) -> Self {
        let terms = terms
            .map(|term| {
                let display = if term.starts_with("file://") {
                    let path = crate::native_path::local_file_uri(
                        term,
                        crate::native_path::ADDRESS_URI_LIMIT,
                    )
                    .ok()?;
                    display_native_name(path.as_os_str())
                } else {
                    fold_display_query(term)
                };
                Some(glib::casefold(display))
            })
            .collect();
        Self { terms }
    }

    /// All terms must occur in at least one of the supplied display fields.
    pub(super) fn matches<const N: usize>(&self, fields: &[&str; N]) -> bool {
        let Some(terms) = &self.terms else {
            return false;
        };
        if terms.is_empty() {
            return true;
        }
        let fields = fields.map(glib::casefold);
        terms
            .iter()
            .all(|term| fields.iter().any(|field| display_contains(field, term)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_can_match_separate_fields_without_accepting_a_missing_term() {
        let query = PathQuery::new("first second");
        assert!(query.matches(&["first field", "second field"]));
        assert!(!query.matches(&["first field"]));
        assert!(!query.matches(&[]));
        assert!(PathQuery::new(" ").matches(&[]));
    }

    #[test]
    fn ordinary_path_search_keeps_tab_filters_literal() {
        let query = PathQuery::new("is:remote");
        assert!(query.matches(&["/work/is:remote"]));
        assert!(!query.matches(&["sftp://example.org/work"]));
    }
}
