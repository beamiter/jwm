//! The App Windows gesture, card grouping and window search share one
//! identity rule. Compare names directly when no owned group key is needed.

fn application_name(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && !value.eq_ignore_ascii_case("unknown")).then_some(value)
}

pub(super) fn identity<'a>(class: &'a str, instance: &'a str) -> Option<(&'static str, &'a str)> {
    application_name(class)
        .map(|name| ("class:", name))
        .or_else(|| application_name(instance).map(|name| ("instance:", name)))
}

/// Distinct anonymous windows never form an application group.
pub(in crate::jwm::features) fn same_application(
    class: &str,
    instance: &str,
    other_class: &str,
    other_instance: &str,
) -> bool {
    let Some((kind, name)) = identity(class, instance) else {
        return false;
    };
    identity(other_class, other_instance)
        .is_some_and(|(other_kind, other)| kind == other_kind && name.eq_ignore_ascii_case(other))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers_share_a_complete_identity_in_the_same_namespace() {
        for (first, second, expected) in [
            (("  Editor", "left"), ("EDITOR ", "right"), true),
            (("未知", "left"), ("未知", "right"), true),
            (("Éditeur", ""), ("éditeur", ""), false),
            (("Editor", ""), ("Editor Plus", ""), false),
            (("Editor", "shared"), ("Browser", "shared"), false),
            (("Editor", ""), (" unknown ", "Editor"), false),
            ((" ", "Editor"), ("UNKNOWN", " editor "), true),
            (("unknown", ""), ("", "Unknown"), false),
        ] {
            assert_eq!(
                same_application(first.0, first.1, second.0, second.1),
                expected,
                "{first:?}, {second:?}"
            );
        }
    }
}
