//! Explicit Apps and Pinned scopes share the launcher's ranked words, but
//! quoted phrases, exclusions and named fields are mandatory. Keep filter
//! keys independent of launch arguments and the identity used for pins.
use super::super::search_terms::{self, Term};
use std::borrow::Cow;

#[derive(Clone, Copy)]
pub(crate) struct AppFields<'a> {
    pub search: &'a str,
    pub aliases: &'a [String],
    pub name: &'a str,
    pub desktop: bool,
}

impl<'a> AppFields<'a> {
    /// The catalog stores a desktop label and Exec in one string. Keep
    /// their separator out of phrase and subsequence matches. A PATH
    /// entry has only the name, which may itself contain spaces.
    pub(super) fn search_fields(self) -> impl Iterator<Item = &'a str> + Clone {
        let command = self
            .search
            .strip_prefix(self.name)
            .and_then(|rest| rest.strip_prefix(' '));
        let first = if command.is_some() {
            self.name
        } else {
            self.search
        };
        std::iter::once(first).chain(command)
    }
}

#[derive(Clone, Copy)]
enum Field {
    Name,
    Alias,
    State,
}

fn field(key: &str) -> Option<Field> {
    match key {
        "name" | "名称" => Some(Field::Name),
        "alias" | "别名" | "关键词" => Some(Field::Alias),
        "is" | "状态" => Some(Field::State),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct AppFilter<'a> {
    desktop: Option<bool>,
    pinned: Option<bool>,
    text: Vec<Term<'a, Field>>,
}

impl<'a> AppFilter<'a> {
    pub(super) fn ranked(needle: &'a str) -> Option<(Cow<'a, str>, Self)> {
        let mut filter = Self::default();
        let words = search_terms::ranked(needle, field, |term| {
            if matches!(term.field, Some(Field::State)) {
                let (slot, positive) = match term.value {
                    "desktop" | "桌面" => (&mut filter.desktop, true),
                    "path" | "命令" => (&mut filter.desktop, false),
                    "pinned" | "收藏" | "固定" => (&mut filter.pinned, true),
                    "unpinned" | "未收藏" | "未固定" => (&mut filter.pinned, false),
                    _ => return None,
                };
                let required = positive != term.excluded;
                if slot.replace(required).is_some_and(|old| old != required) {
                    return None;
                }
            } else {
                filter.text.push(term);
            }
            Some(())
        })?;
        Some((words, filter))
    }

    pub(super) fn matches_pin(&self, pinned: bool) -> bool {
        self.pinned.is_none_or(|required| required == pinned)
    }

    pub(super) fn matches(&self, app: AppFields<'_>) -> bool {
        if self.desktop.is_some_and(|required| required != app.desktop) {
            return false;
        }
        self.text.iter().all(|term| {
            let alias = || app.aliases.iter().any(|value| value.contains(term.value));
            let found = match term.field {
                Some(Field::State) => unreachable!("state resolved during parsing"),
                Some(Field::Name) => app.name.contains(term.value),
                Some(Field::Alias) => alias(),
                None => app.search_fields().any(|field| field.contains(term.value)) || alias(),
            };
            found != term.excluded
        })
    }
}
