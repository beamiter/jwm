//! Parse once per edit. Match only the sender, message and displayed action
//! labels. Opaque action keys belong to dispatch, never to text search.
use super::{NotificationAction, NotificationRecord};
use crate::jwm::features::search_terms::{self, Comparison, TextTerm};
use smallvec::SmallVec;

#[derive(Clone, Copy)]
enum Field {
    App,
    Title,
    Body,
    Text,
    Action,
    State,
    Has,
    Age,
}

bitflags::bitflags! {
    #[derive(Clone, Copy)]
    struct Flags: u8 {
        const LOW      = 1;
        const NORMAL   = 2;
        const CRITICAL = 4;
        const MUTED    = 8;
        const ACTIONS  = 16;
        const BODY     = 32;
    }
}

impl Flags {
    fn for_record(record: &NotificationRecord) -> Self {
        let mut flags = match record.urgency {
            0 => Self::LOW,
            1 => Self::NORMAL,
            2 => Self::CRITICAL,
            _ => Self::empty(),
        };
        flags.set(Self::MUTED, record.suppressed);
        flags.set(Self::ACTIONS, !record.actions.is_empty());
        flags.set(Self::BODY, !record.body.is_empty());
        flags
    }

    // One malformed choice invalidates even a negated group.
    fn choices(field: Field, value: &str) -> Option<Self> {
        let mut flags = Self::empty();
        for item in value.split([',', '，', '、']) {
            flags |= match (field, item) {
                (Field::State, "low" | "低") => Self::LOW,
                (Field::State, "normal" | "普通") => Self::NORMAL,
                (Field::State, "critical" | "紧急") => Self::CRITICAL,
                (Field::State, "muted" | "免打扰") => Self::MUTED,
                (Field::Has, "actions" | "操作") => Self::ACTIONS,
                (Field::Has, "body" | "正文") => Self::BODY,
                _ => return None,
            };
        }
        Some(flags)
    }
}

fn age_unit(unit: &str) -> Option<u32> {
    match unit {
        "s" | "ｓ" | "秒" => Some(1),
        "m" | "ｍ" | "分" | "分钟" => Some(60),
        "h" | "ｈ" | "时" | "小时" => Some(3_600),
        "d" | "ｄ" | "天" | "日" => Some(86_400),
        _ => None,
    }
}

#[derive(Default)]
pub(in crate::jwm::features) struct NotificationSearch<'a> {
    now_unix_ms: u64,
    ages: SmallVec<[(Comparison, bool); 1]>,
    conditions: SmallVec<[(Flags, bool); 2]>,
    text: SmallVec<[TextTerm<'a, Field>; 2]>,
    buttons: SmallVec<[TextTerm<'a, Field>; 1]>,
}

impl<'a> NotificationSearch<'a> {
    pub(in crate::jwm::features) fn parse(normalized: &'a str, now_unix_ms: u64) -> Option<Self> {
        use Field::*;
        let terms = search_terms::parse(normalized, |key| match key {
            "app" | "应用" | "发送者" => Some(App),
            "title" | "标题" => Some(Title),
            "body" | "正文" => Some(Body),
            "text" | "文本" => Some(Text),
            "action" | "操作" => Some(Action),
            "is" | "状态" => Some(State),
            "has" | "有" => Some(Has),
            "age" | "距今" | "时间" => Some(Age),
            _ => None,
        })?;
        let mut filter = Self {
            now_unix_ms,
            ..Self::default()
        };
        for term in terms {
            match term.field {
                Some(field @ (State | Has)) => filter
                    .conditions
                    .push((Flags::choices(field, term.value)?, !term.excluded)),
                Some(Age) => filter
                    .ages
                    .push((Comparison::parse(term.value, age_unit)?, !term.excluded)),
                Some(Action) => filter.buttons.push(TextTerm::new(term)),
                _ => filter.text.push(TextTerm::new(term)),
            }
        }
        Some(filter)
    }

    pub(in crate::jwm::features) fn age_snapshot_ms(&self) -> Option<u64> {
        (!self.ages.is_empty()).then_some(self.now_unix_ms)
    }

    fn matches_message(&self, record: &NotificationRecord) -> bool {
        if !self.ages.is_empty() {
            // Use the same snapshot as the visible labels. An unknown or
            // future timestamp cannot satisfy even an excluded age.
            let posted = record.posted_unix_ms;
            if posted == 0 || posted > self.now_unix_ms {
                return false;
            }
            let seconds = (self.now_unix_ms - posted) / 1_000;
            if self
                .ages
                .iter()
                .any(|&(test, required)| test.matches(seconds) != required)
            {
                return false;
            }
        }
        if !self.conditions.is_empty() {
            let flags = Flags::for_record(record);
            if self
                .conditions
                .iter()
                .any(|&(choices, required)| flags.intersects(choices) != required)
            {
                return false;
            }
        }
        let fields = [&record.app, &record.summary, &record.body];
        let mut folded = [None, None, None];
        self.text.iter().all(|term| {
            let mut contains = |index: usize| term.contains(fields[index], &mut folded[index]);
            let found = match term.field {
                Some(Field::App) => contains(0),
                Some(Field::Title) => contains(1),
                Some(Field::Body) => contains(2),
                Some(Field::Text) | None => (0..3).any(contains),
                _ => unreachable!("metadata and buttons are compiled separately"),
            };
            found != term.excluded
        })
    }

    /// None removes the message. An empty list means a genuine action-less
    /// message, on which Enter dismisses. Never synthesize such a row by
    /// filtering away its last action.
    pub(in crate::jwm::features) fn visible_actions(
        &self,
        record: &NotificationRecord,
    ) -> Option<Vec<NotificationAction>> {
        if !self.matches_message(record) {
            return None;
        }
        if self.buttons.is_empty() {
            return Some(record.actions.clone());
        }
        let mut shown = Vec::new();
        for button in &record.actions {
            let mut folded = None;
            let mut matches = true;
            for term in &self.buttons {
                let found = term.contains(&button.label, &mut folded);
                if term.excluded {
                    // Exclusions apply to the entire record, even if another
                    // term has already ruled out this particular button.
                    if found {
                        return None;
                    }
                } else {
                    matches &= found;
                }
            }
            if matches {
                shown.push(button.clone());
            }
        }
        (!shown.is_empty() || self.buttons.iter().all(|t| t.excluded)).then_some(shown)
    }
}
