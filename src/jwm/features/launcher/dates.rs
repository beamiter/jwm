//! Calendar arithmetic is opt-in. A plain 2026-09-01 remains subtraction,
//! and "date" without a colon remains an ordinary launcher query.

use super::{CalculationDetails, MAX_EXPRESSION_CHARS, QueryMode, math_char};
use chrono::{Datelike, Days, Local, Months, NaiveDate, Weekday};

pub(super) const DATE_HINT: &str = "Try today, next Fri, YYYY-MM-DD, YYYY-DDD or YYYY-Www-D";
const OFFSET_HINT: &str = "Try +3d, -2w, +1mo, -1y, +5 weekdays or to tomorrow";
const RANGE_HINT: &str = "Use a year from 0001 to 9999";

fn date_char(ch: char) -> char {
    match ch {
        '\u{3000}' => ' ',
        ch => math_char(ch).to_ascii_lowercase(),
    }
}

pub(super) fn parse(query: &str, explain: bool) -> Option<(QueryMode, Option<CalculationDetails>)> {
    let (prefix, text) = query.split_once([':', '：'])?;
    if prefix != "日期" && !prefix.chars().map(date_char).eq("date".chars()) {
        return None;
    }
    if query.chars().nth(MAX_EXPRESSION_CHARS).is_some() {
        return Some((QueryMode::CalculatorHint("Date query too long"), None));
    }
    let text = text.trim();
    let normalized;
    let text = if text.is_ascii() && !text.bytes().any(|b| b.is_ascii_uppercase()) {
        text
    } else {
        normalized = text.chars().map(date_char).collect::<String>();
        &normalized
    };
    if text.is_empty() {
        return Some((
            QueryMode::CalculatorHint("Try today + 1 month or YYYY-MM-DD - 5 weekdays"),
            None,
        ));
    }
    // Both ends of a range share one snapshot of the local day.
    Some(
        evaluate(text, Local::now().date_naive(), explain)
            .unwrap_or_else(|reason| (QueryMode::CalculatorHint(reason), None)),
    )
}

fn evaluate(
    text: &str,
    today: NaiveDate,
    explain: bool,
) -> Result<(QueryMode, Option<CalculationDetails>), &'static str> {
    let weekdays = text.strip_prefix("工作日").or_else(|| {
        text.strip_prefix("weekdays")
            .or_else(|| text.strip_prefix("workdays"))
            .or_else(|| text.strip_prefix("business days"))
            .filter(|tail| tail.is_empty() || tail.starts_with(char::is_whitespace))
    });
    let text = weekdays.map_or(text, str::trim_start);
    // A standalone "to" separates endpoints. Never split "today" or "tomorrow".
    let range = text.split_once(['到', '至']).or_else(|| {
        text.match_indices("to").find_map(|(i, _)| {
            let (left, right) = (&text[..i], &text[i + 2..]);
            (left.ends_with(char::is_whitespace) && right.starts_with(char::is_whitespace))
                .then_some((left, right))
        })
    });
    if let Some((left, right)) = range {
        let start = endpoint(left.trim_end(), today)?.date;
        let end = endpoint(right.trim_start(), today)?.date;
        let mode = if weekdays.is_some() {
            QueryMode::WeekdaySpan(weekday_count(start, end))
        } else {
            QueryMode::DateSpan((end - start).num_days())
        };
        return Ok((
            mode,
            explain.then(|| span_details(start, end, weekdays.is_some())),
        ));
    }
    if weekdays.is_some() {
        return Err("Try weekdays today to next Friday");
    }
    let result = endpoint(text, today)?;
    Ok((
        QueryMode::Date(result.date),
        explain.then(|| date_details(result, today)),
    ))
}

/// Day 1 is Monday, 0001-01-01. Count through each date for a forward
/// range (start, end]. Going backward, count *before* both dates instead
/// so that [end, start) still skips the starting day.
fn weekday_count(start: NaiveDate, end: NaiveDate) -> i64 {
    let before = i32::from(end < start);
    let count = |date: NaiveDate| {
        let days = date.num_days_from_ce() - before;
        days / 7 * 5 + (days % 7).min(5)
    };
    i64::from(count(end) - count(start))
}

// A meeting resolves relative dates only after its source time zone is known.
pub(super) struct DateSpec {
    anchor: Anchor,
    steps: smallvec::SmallVec<[Offset; 2]>,
}

enum Anchor {
    Exact(NaiveDate),
    Relative(i64),
    Weekday { week: i64, day: Weekday },
}

impl Anchor {
    fn resolve(self, today: NaiveDate) -> Result<NaiveDate, &'static str> {
        match self {
            Self::Exact(date) => Ok(date),
            Self::Relative(days) => shift(today, days),
            Self::Weekday { week, day } => {
                let target = i64::from(day.num_days_from_monday());
                let current = i64::from(today.weekday().num_days_from_monday());
                shift(today, week * 7 + target - current)
            }
        }
    }
}

fn read_weekday(text: &str) -> Option<(Anchor, &str)> {
    if let Some((which, rest)) = text.split_once(char::is_whitespace)
        && let Some(week) = match which {
            "this" => Some(0),
            "next" => Some(1),
            "last" => Some(-1),
            _ => None,
        }
    {
        let rest = rest.trim_start();
        let tail = rest.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        let day = rest[..rest.len() - tail.len()].parse().ok()?;
        return Some((Anchor::Weekday { week, day }, tail));
    }
    let mut chars = text.chars();
    let (week, rest) = match chars.next()? {
        '上' => (-1, chars.as_str()),
        '下' => (1, chars.as_str()),
        '本' | '这' => (0, chars.as_str()),
        _ => (0, text),
    };
    let (day, tail) = chinese_weekday(rest)?;
    Some((Anchor::Weekday { week, day }, tail))
}

fn chinese_weekday(rest: &str) -> Option<(Weekday, &str)> {
    let rest = rest
        .strip_prefix('周')
        .or_else(|| rest.strip_prefix("星期"))?;
    let mut chars = rest.chars();
    let day = match chars.next()? {
        '一' => Weekday::Mon,
        '二' => Weekday::Tue,
        '三' => Weekday::Wed,
        '四' => Weekday::Thu,
        '五' => Weekday::Fri,
        '六' => Weekday::Sat,
        '日' | '天' => Weekday::Sun,
        _ => return None,
    };
    Some((day, chars.as_str()))
}

fn read_anchor(text: &str) -> Result<(Anchor, &str), &'static str> {
    if !text.starts_with(|c: char| c.is_ascii_digit()) {
        for (english, chinese, delta) in [
            ("today", "今天", 0),
            ("tomorrow", "明天", 1),
            ("yesterday", "昨天", -1),
        ] {
            if let Some(tail) = text
                .strip_prefix(english)
                .or_else(|| text.strip_prefix(chinese))
            {
                return Ok((Anchor::Relative(delta), tail));
            }
        }
        return read_weekday(text).ok_or(DATE_HINT);
    }
    // Chrono accepts unpadded fields. Require a complete date even while editing.
    // YYYY-DDD has a third digit where YYYY-MM-DD has a second hyphen.
    let iso_week = text.as_bytes().get(5) == Some(&b'w');
    let ordinal = !iso_week && text.as_bytes().get(7).is_some_and(u8::is_ascii_digit);
    let (raw, tail) = text
        .split_at_checked(if ordinal { 8 } else { 10 })
        .ok_or(DATE_HINT)?;
    if !raw.bytes().enumerate().all(|(i, b)| match (iso_week, i) {
        (_, 4) | (true, 8) => b == b'-',
        (false, 7) if !ordinal => b == b'-',
        (true, 5) => b == b'w',
        _ => b.is_ascii_digit(),
    }) {
        return Err(DATE_HINT);
    }
    if raw.starts_with("0000") {
        return Err(RANGE_HINT);
    }
    let date = if iso_week {
        // The ISO week year can differ from the calendar year at either end.
        let date = NaiveDate::parse_from_str(raw, "%G-w%V-%u")
            .map_err(|_| "Check the ISO week and weekday (1–7)")?;
        checked_date(Some(date))?
    } else if ordinal {
        NaiveDate::parse_from_str(raw, "%Y-%j").map_err(|_| "Use 001–365, or 366 in a leap year")?
    } else {
        raw.parse().map_err(|_| "Check the month and day")?
    };
    Ok((Anchor::Exact(date), tail))
}

#[derive(Clone, Copy)]
enum Period {
    Week,
    Month,
    Quarter,
    Year,
}

#[derive(Clone, Copy)]
struct Boundary {
    relative: i8,
    kind: BoundaryKind,
}

#[derive(Clone, Copy)]
enum BoundaryKind {
    Edge { period: Period, end: bool },
    // None selects the last occurrence, which may be the fourth or fifth.
    MonthWeekday { day: Weekday, nth: Option<u8> },
    MonthWorkday(Option<u8>),
}

// A 31-day month has at most 23 workdays. Keep the exact spellings
// together so malformed ordinals such as 11st or 第01 aren't dates.
const MONTH_ORDINALS: [(&str, &str, &str, &str); 23] = [
    ("1st", "first", "第1", "第一"),
    ("2nd", "second", "第2", "第二"),
    ("3rd", "third", "第3", "第三"),
    ("4th", "fourth", "第4", "第四"),
    ("5th", "fifth", "第5", "第五"),
    ("6th", "sixth", "第6", "第六"),
    ("7th", "seventh", "第7", "第七"),
    ("8th", "eighth", "第8", "第八"),
    ("9th", "ninth", "第9", "第九"),
    ("10th", "tenth", "第10", "第十"),
    ("11th", "eleventh", "第11", "第十一"),
    ("12th", "twelfth", "第12", "第十二"),
    ("13th", "thirteenth", "第13", "第十三"),
    ("14th", "fourteenth", "第14", "第十四"),
    ("15th", "fifteenth", "第15", "第十五"),
    ("16th", "sixteenth", "第16", "第十六"),
    ("17th", "seventeenth", "第17", "第十七"),
    ("18th", "eighteenth", "第18", "第十八"),
    ("19th", "nineteenth", "第19", "第十九"),
    ("20th", "twentieth", "第20", "第二十"),
    ("21st", "twenty-first", "第21", "第二十一"),
    ("22nd", "twenty-second", "第22", "第二十二"),
    ("23rd", "twenty-third", "第23", "第二十三"),
];

// A month is only a valid anchor inside a complete selector. Never let a
// partial YYYY-MM-DD or a time on its own silently select the first day.
fn month_start(year: &str, month: &str) -> Option<NaiveDate> {
    if year == "0000"
        || !(1..=2).contains(&month.len())
        || !year
            .bytes()
            .chain(month.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    NaiveDate::from_ymd_opt(year.parse().ok()?, month.parse().ok()?, 1)
}

impl Boundary {
    fn read(text: &str) -> Option<(Self, Option<NaiveDate>, &str)> {
        use BoundaryKind::*;
        if !text.starts_with(|c: char| c.is_ascii()) {
            return Self::read_chinese(text, None);
        }
        if let Some((year, rest)) = text.split_at_checked(4)
            && let Some(rest) = rest.strip_prefix('年')
        {
            let (month, _) = rest.split_once('月')?;
            let first = month_start(year, month)?;
            return Self::read_chinese(&rest[month.len()..], Some(first));
        }
        // Require "of" and a month for an occurrence. Bare "last Fri"
        // still means Friday of the previous week.
        let (word, rest) = text.split_once(char::is_whitespace)?;
        let (day, rest) = match word {
            "start" | "end" => (None, rest),
            _ => {
                let (day, rest) = rest.trim_start().split_once(char::is_whitespace)?;
                if day == "business" {
                    let rest = rest
                        .trim_start()
                        .strip_prefix("day")?
                        .strip_prefix(char::is_whitespace)?;
                    (Some("workday"), rest)
                } else {
                    (Some(day), rest)
                }
            }
        };
        let rest = rest
            .trim_start()
            .strip_prefix("of")?
            .strip_prefix(char::is_whitespace)?
            .trim_start();
        let (relative, period, first, tail) = if rest.starts_with(|c: char| c.is_ascii_digit()) {
            let (year, rest) = rest.split_at_checked(4)?;
            let (month, tail) = rest.strip_prefix('-')?.split_at_checked(2)?;
            (0, Period::Month, Some(month_start(year, month)?), tail)
        } else {
            let rest = rest.strip_prefix("the ").unwrap_or(rest).trim_start();
            let (relative, rest) = match rest.split_once(char::is_whitespace) {
                Some(("last", tail)) => (-1, tail.trim_start()),
                Some(("next", tail)) => (1, tail.trim_start()),
                Some(("this", tail)) => (0, tail.trim_start()),
                _ => (0, rest),
            };
            let tail = rest.trim_start_matches(|c: char| c.is_ascii_alphabetic());
            let period = match &rest[..rest.len() - tail.len()] {
                "week" => Period::Week,
                "month" => Period::Month,
                "quarter" => Period::Quarter,
                "year" => Period::Year,
                _ => return None,
            };
            (relative, period, None, tail)
        };
        if !tail.is_empty()
            && !tail.starts_with(char::is_whitespace)
            && !tail.starts_with(['+', '-'])
        {
            return None;
        }
        let kind = if let Some(day) = day {
            if !matches!(period, Period::Month) {
                return None;
            }
            let nth = match word {
                "last" => None,
                _ => Some(
                    1 + MONTH_ORDINALS
                        .iter()
                        .position(|&(digits, name, _, _)| word == digits || word == name)?
                        as u8,
                ),
            };
            match day {
                "workday" | "weekday" => MonthWorkday(nth),
                _ if nth.is_some_and(|n| n > 5) => return None,
                _ => MonthWeekday {
                    day: day.parse().ok()?,
                    nth,
                },
            }
        } else {
            Edge {
                period,
                end: word == "end",
            }
        };
        Some((Self { relative, kind }, first, tail))
    }

    fn read_chinese(
        text: &str,
        first: Option<NaiveDate>,
    ) -> Option<(Self, Option<NaiveDate>, &str)> {
        use BoundaryKind::*;
        use Period::*;
        let mut chars = text.chars();
        let relative = match chars.next()? {
            '上' => -1,
            '下' => 1,
            '本' | '这' => 0,
            '去' if chars.as_str().starts_with('年') => -1,
            '明' if chars.as_str().starts_with('年') => 1,
            '今' if chars.as_str().starts_with('年') => 0,
            _ => {
                chars = text.chars();
                0
            }
        };
        if text.starts_with(['上', '下', '这']) && chars.as_str().starts_with('个') {
            chars.next();
            if !chars.as_str().starts_with(['月', '周', '季']) {
                return None;
            }
        }
        let period = match chars.next()? {
            '周' => Week,
            '月' => Month,
            '季' => {
                if chars.as_str().starts_with('度') {
                    chars.next();
                }
                Quarter
            }
            '年' => Year,
            '第' | '最' if text.starts_with(['第', '最']) => {
                chars = text.chars();
                Month
            }
            _ => return None,
        };
        let rest = chars.as_str().trim_start();
        if matches!(period, Month)
            && (first.is_some() || !text.starts_with('月'))
            && rest.starts_with(['第', '最'])
        {
            let (ordinal, rest) = rest.split_once('个')?;
            let nth = match ordinal {
                "最后一" | "最后1" => None,
                _ => Some(
                    1 + MONTH_ORDINALS
                        .iter()
                        .position(|&(_, _, digits, word)| ordinal == digits || ordinal == word)?
                        as u8,
                ),
            };
            let rest = rest.trim_start();
            let (kind, tail) = if let Some(tail) = rest.strip_prefix("工作日") {
                (MonthWorkday(nth), tail)
            } else {
                let (day, tail) = chinese_weekday(rest)?;
                if nth.is_some_and(|n| n > 5) {
                    return None;
                }
                (MonthWeekday { day, nth }, tail)
            };
            return Some((Self { relative, kind }, first, tail));
        }
        let end = match chars.next()? {
            '初' => false,
            '末' => true,
            '底' if matches!(period, Month | Year) => true,
            _ => return None,
        };
        Some((
            Self {
                relative,
                kind: Edge { period, end },
            },
            first,
            chars.as_str(),
        ))
    }

    fn apply(self, date: NaiveDate) -> Result<NaiveDate, &'static str> {
        let relative = i64::from(self.relative);
        let (period, end) = match self.kind {
            BoundaryKind::Edge { period, end } => (period, end),
            BoundaryKind::MonthWorkday(nth) => {
                // Count from just outside the month so its first and last
                // days are eligible even at the edges of years 0001 and 9999.
                let first = shift_months(date.with_day(1).ok_or(RANGE_HINT)?, relative)?;
                let (base, count) = match nth {
                    Some(n) => (first.pred_opt(), i64::from(n)),
                    None => (first.checked_add_months(Months::new(1)), -1),
                };
                let base = base.ok_or(RANGE_HINT)?;
                let result = shift(base, weekday_delta(base.weekday(), count))?;
                return (result.month() == first.month())
                    .then_some(result)
                    .ok_or("No such workday in this month (Mon–Fri)");
            }
            BoundaryKind::MonthWeekday { day, nth } => {
                let date = shift_months(date, relative)?;
                let find =
                    |n| NaiveDate::from_weekday_of_month_opt(date.year(), date.month(), day, n);
                return match nth {
                    Some(n) => find(n),
                    None => find(5).or_else(|| find(4)),
                }
                .ok_or("No such weekday occurrence in this month");
            }
        };
        let (month, months) = match period {
            Period::Week => {
                let target = if end { 6 } else { 0 };
                return shift(
                    date,
                    relative * 7 + target - i64::from(date.weekday().num_days_from_monday()),
                );
            }
            Period::Month => (date.month(), 1),
            Period::Quarter => ((date.quarter() - 1) * 3 + 1, 3),
            Period::Year => (1, 12),
        };
        let start = NaiveDate::from_ymd_opt(date.year(), month, 1).ok_or(RANGE_HINT)?;
        let start = shift_months(start, relative * i64::from(months))?;
        if !end {
            return Ok(start);
        }
        // Only the result must be in range. January 1 of year 10000
        // is a valid intermediate for December 31 of year 9999.
        checked_date(
            start
                .checked_add_months(Months::new(months))
                .and_then(|next| next.pred_opt()),
        )
    }

    fn label(self) -> String {
        let relative = match self.relative {
            -1 => "last ",
            1 => "next ",
            _ => "",
        };
        let (period, end) = match self.kind {
            BoundaryKind::Edge { period, end } => (period, end),
            BoundaryKind::MonthWorkday(nth) => {
                let ordinal = nth.map_or("Last", |n| MONTH_ORDINALS[usize::from(n - 1)].0);
                return format!("{ordinal} workday of {relative}month  ·  Mon–Fri only");
            }
            BoundaryKind::MonthWeekday { day, nth } => {
                let ordinal = ["Last", "First", "Second", "Third", "Fourth", "Fifth"];
                return format!(
                    "{} {day} of {relative}month",
                    ordinal[usize::from(nth.unwrap_or(0))]
                );
            }
        };
        let edge = if end { "End" } else { "Start" };
        let period = match period {
            Period::Week => "week",
            Period::Month => "month",
            Period::Quarter => "quarter",
            Period::Year => "year",
        };
        format!("{edge} of {relative}{period}")
    }
}

// Leave the clock and city untouched. Resolve an implicit "today" only
// after the caller knows the source zone, including at a date boundary.
pub(super) fn read_date(text: &str) -> Result<(DateSpec, &str), &'static str> {
    let mut steps = smallvec::SmallVec::new();
    let (anchor, mut tail) = if let Some((boundary, first, rest)) = Boundary::read(text) {
        steps.push(Offset::Boundary(boundary));
        if let Some(first) = first {
            (Anchor::Exact(first), rest)
        } else {
            match read_anchor(rest.trim_start()) {
                Err(DATE_HINT) => (Anchor::Relative(0), rest),
                result => result?,
            }
        }
    } else {
        read_anchor(text)?
    };
    let mut has_boundary = !steps.is_empty();
    loop {
        let rest = tail.trim_start();
        if rest.starts_with(['+', '-', '加', '减']) {
            let (offset, remaining) = read_offset(rest)?;
            steps.push(offset);
            tail = remaining;
        } else if !has_boundary
            && (rest.len() < tail.len() || !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
            && let Some((boundary, None, remaining)) = Boundary::read(rest)
        {
            steps.push(Offset::Boundary(boundary));
            has_boundary = true;
            tail = remaining;
        } else {
            break;
        }
    }
    Ok((DateSpec { anchor, steps }, tail))
}

struct Endpoint {
    start: NaiveDate,
    date: NaiveDate,
    previous: NaiveDate,
    last: Offset,
    steps: usize,
}

fn endpoint(text: &str, today: NaiveDate) -> Result<Endpoint, &'static str> {
    let (spec, tail) = read_date(text)?;
    if !tail.trim().is_empty() {
        return Err(OFFSET_HINT);
    }
    spec.apply(today)
}

impl DateSpec {
    pub(super) fn resolve(self, today: NaiveDate) -> Result<NaiveDate, &'static str> {
        Ok(self.apply(today)?.date)
    }

    fn apply(self, today: NaiveDate) -> Result<Endpoint, &'static str> {
        let start = self.anchor.resolve(today)?;
        let mut result = Endpoint {
            start,
            date: start,
            previous: start,
            last: Offset::Days(0),
            steps: self.steps.len(),
        };
        // Apply each step to the preceding result, preserving month clamps.
        for step in self.steps {
            result.previous = result.date;
            result.date = step.apply(result.previous)?;
            result.last = step;
        }
        Ok(result)
    }
}

#[derive(Clone, Copy)]
enum Offset {
    Boundary(Boundary),
    Days(i64),
    Months(i64),
    Quarters(i64),
    Years(i64),
    Weekdays(i64),
}

fn read_offset(text: &str) -> Result<(Offset, &str), &'static str> {
    let (sign, rest) = if let Some(rest) = text.strip_prefix(['+', '加']) {
        (1, rest)
    } else if let Some(rest) = text.strip_prefix(['-', '减']) {
        (-1, rest)
    } else {
        return Err(OFFSET_HINT);
    };
    let rest = rest.trim_start();
    let unit = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let count: u32 = rest[..rest.len() - unit.len()]
        .parse()
        .map_err(|_| OFFSET_HINT)?;
    // Widen before multiplying weeks or years, even for u32::MAX.
    let n = sign * i64::from(count);
    // Spaces can introduce a meeting clock. Keep "business days" together.
    let unit = unit.trim_start();
    let last_word = unit.strip_prefix("business ").unwrap_or(unit);
    let tail = last_word.trim_start_matches(|c: char| {
        !c.is_whitespace()
            && !matches!(c, '+' | '-' | '加' | '减')
            && !matches!(
                c,
                '本' | '这' | '上' | '下' | '今' | '明' | '去' | '第' | '最'
            )
    });
    let offset = match &unit[..unit.len() - tail.len()] {
        "day" | "days" | "d" | "天" | "日" => Offset::Days(n),
        "week" | "weeks" | "w" | "周" | "星期" | "个星期" => Offset::Days(n * 7),
        "month" | "months" | "mo" | "月" | "个月" => Offset::Months(n),
        "quarter" | "quarters" | "q" | "季度" | "个季度" => Offset::Quarters(n),
        "year" | "years" | "y" | "yr" | "年" => Offset::Years(n),
        "weekday" | "weekdays" | "wd" | "workday" | "workdays" | "business day"
        | "business days" | "工作日" | "个工作日" => Offset::Weekdays(n),
        _ => return Err(OFFSET_HINT),
    };
    Ok((offset, tail))
}

impl Offset {
    fn apply(self, start: NaiveDate) -> Result<NaiveDate, &'static str> {
        let delta = match self {
            Self::Boundary(boundary) => return boundary.apply(start),
            Self::Days(0) => return Ok(start),
            Self::Days(n) => return shift(start, n),
            Self::Weekdays(n) => return shift(start, weekday_delta(start.weekday(), n)),
            Self::Months(n) => n,
            Self::Quarters(n) => n * 3,
            Self::Years(n) => n * 12,
        };
        shift_months(start, delta)
    }
}

fn shift_months(start: NaiveDate, delta: i64) -> Result<NaiveDate, &'static str> {
    if delta == 0 {
        return Ok(start);
    }
    // Jump directly to the destination. January 31 + 2 months must
    // reach March 31 even though February would clamp the day.
    let months = Months::new(delta.unsigned_abs().try_into().map_err(|_| RANGE_HINT)?);
    checked_date(if delta >= 0 {
        start.checked_add_months(months)
    } else {
        start.checked_sub_months(months)
    })
}

/// Index weekdays from Monday going forward and Friday going backward.
/// A weekend start uses the nearest preceding weekday in that direction
/// as its anchor, discounting any weekend days already passed.
fn weekday_delta(day: Weekday, n: i64) -> i64 {
    if n == 0 {
        return 0;
    }
    let index = if n > 0 {
        day.num_days_from_monday()
    } else {
        Weekday::Fri.days_since(day)
    };
    let weekends = (n.abs() + i64::from(index.min(4))) / 5;
    let passed = i64::from(index.saturating_sub(4));
    n.signum() * (n.abs() + 2 * weekends - passed)
}

// Calendar days are independent of local DST transitions.
fn shift(start: NaiveDate, delta: i64) -> Result<NaiveDate, &'static str> {
    let days = Days::new(delta.unsigned_abs());
    checked_date(if delta >= 0 {
        start.checked_add_days(days)
    } else {
        start.checked_sub_days(days)
    })
}

fn checked_date(date: Option<NaiveDate>) -> Result<NaiveDate, &'static str> {
    date.filter(|date| (1..=9999).contains(&date.year()))
        .ok_or(RANGE_HINT)
}

fn date_details(result: Endpoint, today: NaiveDate) -> CalculationDetails {
    let Endpoint {
        start,
        date,
        previous,
        last,
        steps,
    } = result;
    let offset = (date - start).num_days();
    let context = if offset != 0 {
        let unit = if offset.abs() == 1 { "day" } else { "days" };
        let direction = if offset > 0 { "after" } else { "before" };
        format!("{} {unit} {direction} {start}", offset.abs())
    } else {
        match (date - today).num_days() {
            0 => "Today".into(),
            1 => "Tomorrow".into(),
            -1 => "Yesterday".into(),
            n if n > 0 => format!("In {n} days"),
            n => format!("{} days ago", -n),
        }
    };
    let length = if date.leap_year() { 366 } else { 365 };
    let mut lines = Vec::with_capacity(4);
    lines.extend([
        date.format("%A, %B %-d").to_string(),
        format!("Day {} of {length}  ·  Q{}", date.ordinal(), date.quarter()),
        context,
    ]);
    let ending = if start.day() == date.day() {
        ""
    } else {
        "  ·  Last day of month"
    };
    let detail = match last {
        Offset::Boundary(_) | Offset::Days(_) => None,
        Offset::Months(n) => Some((n, "month", ending)),
        Offset::Quarters(n) => Some((n, "quarter", ending)),
        Offset::Years(n) => Some((n, "year", ending)),
        Offset::Weekdays(n) => Some((n, "weekday", "  ·  Mon–Fri only")),
    };
    if steps > 1 {
        lines.push(format!("{steps} steps  ·  Last from {previous}"));
    } else if let Offset::Boundary(boundary) = last {
        lines.push(boundary.label());
    } else if let Some((n, unit, note)) = detail {
        let plural = if n.abs() == 1 { "" } else { "s" };
        lines.push(format!("{n:+} {unit}{plural}{note}"));
    }
    CalculationDetails {
        heading: "Calendar",
        caption: date.format("ISO week %G-W%V").to_string(),
        lines,
    }
}

fn span_details(start: NaiveDate, end: NaiveDate, weekdays: bool) -> CalculationDetails {
    let days = (end - start).num_days();
    let first = start.format("%a  %F  ·  %G-W%V").to_string();
    let last = end.format("%a  %F  ·  %G-W%V").to_string();
    if weekdays {
        let unit = if days.abs() == 1 { "day" } else { "days" };
        return CalculationDetails {
            heading: "Weekdays",
            caption: "Mon–Fri only".into(),
            lines: vec![
                first,
                last,
                "Skip start · count through end".into(),
                format!("{} calendar {unit} apart", days.abs()),
            ],
        };
    }
    let weeks = days.abs() / 7;
    let extra = days.abs() % 7;
    let week_unit = if weeks == 1 { "week" } else { "weeks" };
    let day_unit = if extra == 1 { "day" } else { "days" };
    let summary = match (weeks, extra) {
        (0, 0) => "Same day".into(),
        (0, _) => format!("{extra} {day_unit}"),
        (_, 0) => format!("{weeks} {week_unit}"),
        _ => format!("{weeks} {week_unit}, {extra} {day_unit}"),
    };
    CalculationDetails {
        heading: "Date range",
        caption: "ISO weeks".into(),
        lines: vec![
            first,
            last,
            match days.signum() {
                -1 => format!("{summary} earlier"),
                1 => format!("{summary} later"),
                _ => summary,
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::super::{parse_for_panel, parse_query};
    use super::*;

    fn date(text: &str) -> QueryMode {
        QueryMode::Date(text.parse().unwrap())
    }

    #[test]
    fn relative_dates_use_the_same_local_day_in_both_operands() {
        let today = NaiveDate::from_ymd_opt(2024, 2, 28).unwrap();
        for (text, expected) in [
            ("today", date("2024-02-28")),
            ("明天", date("2024-02-29")),
            ("tomorrow + 1 day", date("2024-03-01")),
            ("today+1d+1w", date("2024-03-07")),
            ("今天减2周", date("2024-02-14")),
            ("今天加1个星期", date("2024-03-06")),
            ("今天加3个工作日", date("2024-03-04")),
            ("yesterday + 1w", date("2024-03-05")),
            ("昨天到明天", QueryMode::DateSpan(2)),
            ("tomorrow to today", QueryMode::DateSpan(-1)),
        ] {
            assert_eq!(evaluate(text, today, false), Ok((expected, None)), "{text}");
        }
    }

    #[test]
    fn offsets_and_ranges_respect_leap_days_and_iso_week_years() {
        for (query, expected) in [
            (" DATE：2024-03-01 − 1D ", date("2024-02-29")),
            ("日期：２０２０－１２－２５＋１周", date("2021-01-01")),
            ("日期：２０２４－０３－０７减１个星期", date("2024-02-29")),
            ("date: 2026-09-01 + 2 weeks", date("2026-09-15")),
            ("日期:2000-02-28加1天", date("2000-02-29")),
            ("date: 2026-09-01 TO 2026-10-01", QueryMode::DateSpan(30)),
            ("日期：2024-03-01至2024-02-28", QueryMode::DateSpan(-2)),
            ("date:2024-02-29 to 2024-02-29", QueryMode::DateSpan(0)),
        ] {
            assert_eq!(parse_query(query), expected, "{query}");
            assert_eq!(parse_for_panel(query).0, expected, "{query}");
        }
        let details = parse_for_panel("date:2021-01-01").1.unwrap();
        assert_eq!(details.caption, "ISO week 2020-W53");
        assert_eq!(details.lines[0], "Friday, January 1");
        let details = parse_for_panel("date:2024-02-29").1.unwrap();
        assert!(details.lines[1].contains("Day 60 of 366"));
    }

    #[test]
    fn weekday_ranges_skip_the_start_and_count_through_the_end_in_either_direction() {
        for (query, expected) in [
            ("date: weekdays 2024-03-01 to 2024-03-04", 1),
            (
                "日期：工作日 ２０２４－０３－０４ 到 ２０２４－０３－０１",
                -1,
            ),
            ("日期：工作日２０２４－０３－０１至２０２４－０３－０３", 0),
            ("date: workdays 2024-03-03 to 2024-03-01", -1),
            ("date: business days 2024-03-04 to 2024-03-03", 0),
            ("date: weekdays 2024-02-29 to 2024-02-29", 0),
            (
                "ＤＡＴＥ：ＷＥＥＫＤＡＹＳ　２０２０－Ｗ５３－５　ＴＯ　２０２１－０１－０４",
                1,
            ),
            (
                "date: weekdays 2024-02-01 -1d to end of month 2024-02-14",
                21,
            ),
            (
                "日期：工作日２０２４－０３－０１月末加１个工作日到２０２４－０４－０５",
                4,
            ),
            ("date: weekdays 0001-01-01 to 9999-12-31", 2_608_614),
            ("date: weekdays 9999-12-31 to 0001-01-01", -2_608_614),
        ] {
            let mode = QueryMode::WeekdaySpan(expected);
            assert_eq!(parse_query(query), mode, "{query}");
            assert_eq!(parse_for_panel(query).0, mode, "{query}");
        }
        let today = NaiveDate::from_ymd_opt(2024, 3, 1).unwrap();
        let (mode, details) =
            evaluate("weekdays start of week to end of week", today, true).unwrap();
        assert_eq!(mode, QueryMode::WeekdaySpan(4));
        let details = details.unwrap();
        assert_eq!(details.heading, "Weekdays");
        assert_eq!(details.caption, "Mon–Fri only");
        assert!(details.lines[2].contains("Skip start"));
        assert_eq!(details.lines[3], "6 calendar days apart");
        let (mode, details) = evaluate("start of week to end of week", today, true).unwrap();
        assert_eq!(mode, QueryMode::DateSpan(6));
        assert_eq!(details.unwrap().lines[2], "6 days later");
    }

    #[test]
    fn weekday_counts_match_day_by_day_walks_starting_on_every_day() {
        for day in 1..=7 {
            let start = NaiveDate::from_ymd_opt(2024, 3, day).unwrap();
            for step in [-1, 1] {
                let mut end = start;
                let mut expected = 0;
                for _ in 0..35 {
                    assert_eq!(weekday_count(start, end), expected, "{start} to {end}");
                    end = shift(end, step).unwrap();
                    if end.weekday().num_days_from_monday() < 5 {
                        expected += step;
                    }
                }
            }
        }
    }

    #[test]
    fn month_and_year_shifts_clamp_only_in_the_destination_month() {
        for (query, expected) in [
            ("date:2024-01-31+1 month", "2024-02-29"),
            ("日期：２０２３－０３－３１减１个月", "2023-02-28"),
            ("ＤＡＴＥ：２０２４－０１－３１＋２ＭＯ", "2024-03-31"),
            ("date: 2024-03-31 - 2 months", "2024-01-31"),
            ("日期：2024-12-31加2月", "2025-02-28"),
            ("date: 2000-02-29 + 1 year", "2001-02-28"),
            ("date: 2000-02-29 - 100 years", "1900-02-28"),
            ("日期：２０００－０２－２９减４年", "1996-02-29"),
            ("date:2024-02-29+1yr", "2025-02-28"),
            ("date:0001-01-31+119987mo", "9999-12-31"),
            ("date:9999-12-31-9998y", "0001-12-31"),
        ] {
            assert_eq!(parse_query(query), date(expected), "{query}");
            assert_eq!(parse_for_panel(query).0, date(expected), "{query}");
        }
        let leap_day = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        let (_, details) = evaluate("今天加1年", leap_day, true).unwrap();
        let lines = details.unwrap().lines;
        assert_eq!(lines[2], "365 days after 2024-02-29");
        assert_eq!(lines[3], "+1 year  ·  Last day of month");
        let (_, details) = evaluate("today - 2 months", leap_day, true).unwrap();
        assert_eq!(details.unwrap().lines[3], "-2 months");
    }

    #[test]
    fn weekdays_skip_only_weekends_and_preserve_a_zero_offset() {
        for (query, expected) in [
            ("date: 2024-03-01 + 1 weekday", "2024-03-04"),
            ("date: 2024-03-04 - 1 business day", "2024-03-01"),
            ("日期：２０２４－０３－０２加１工作日", "2024-03-04"),
            ("日期：２０２４－０３－０３减１工作日", "2024-03-01"),
            ("日期：２０２４－０３－０３减１个工作日", "2024-03-01"),
            ("date: 2024-03-03 + 0 workdays", "2024-03-03"),
            ("date: 2024-03-02 - 0 weekdays", "2024-03-02"),
            ("date: 2024-03-04 − ２ＷＤ", "2024-02-29"),
            ("date: 2023-12-29 + 1 workday", "2024-01-01"),
            ("date: 2024-03-01 + 5 business days", "2024-03-08"),
            (
                "ＤＡＴＥ：２０２４－０３－０１＋２　ＢＵＳＩＮＥＳＳ　ＤＡＹＳ",
                "2024-03-05",
            ),
            ("date: 0001-01-01 + 2608614wd", "9999-12-31"),
            ("date: 9999-12-31 - 2608614wd", "0001-01-01"),
        ] {
            assert_eq!(parse_query(query), date(expected), "{query}");
            assert_eq!(parse_for_panel(query).0, date(expected), "{query}");
        }
        let (_, details) = parse_for_panel("date: 2024-03-01 + 1wd");
        let lines = details.unwrap().lines;
        assert_eq!(lines[2], "3 days after 2024-03-01");
        assert_eq!(lines[3], "+1 weekday  ·  Mon–Fri only");
    }

    #[test]
    fn weekday_arithmetic_matches_counting_from_every_start_day_in_both_directions() {
        for day in 1..=7 {
            let start = NaiveDate::from_ymd_opt(2024, 3, day).unwrap();
            for step in [-1, 1] {
                let mut expected = start;
                for n in 1..=32 {
                    loop {
                        expected = shift(expected, step).unwrap();
                        if expected.weekday().num_days_from_monday() < 5 {
                            break;
                        }
                    }
                    assert_eq!(
                        Offset::Weekdays(step * n).apply(start),
                        Ok(expected),
                        "{start} + {} weekdays",
                        step * n
                    );
                }
            }
        }
    }

    #[test]
    fn ordinal_dates_use_the_calendar_year_and_require_three_digits() {
        for (query, expected) in [
            ("date: 0001-001", date("0001-01-01")),
            ("date: 9999-365", date("9999-12-31")),
            ("date: 1900-060", date("1900-03-01")),
            ("date: 2000-060", date("2000-02-29")),
            ("日期：２０２４－０６０加１天", date("2024-03-01")),
            ("date: 2024-366-1wd", date("2024-12-30")),
            ("date: end of month 2024-032", date("2024-02-29")),
            ("date: 2024-366 to 2025-001", QueryMode::DateSpan(1)),
            ("date: 2021-001 to 2020-W53-5", QueryMode::DateSpan(0)),
            (
                "日期：工作日２０２４－０６４至２０２４－０６０",
                QueryMode::WeekdaySpan(-2),
            ),
        ] {
            assert_eq!(parse_query(query), expected, "{query}");
            assert_eq!(parse_for_panel(query).0, expected, "{query}");
        }
        assert_eq!(
            parse_for_panel("date: 2024-060"),
            parse_for_panel("date: 2024-02-29")
        );
        assert_eq!(parse_query("2024-060"), QueryMode::Answer(1964.0));
        for text in [
            "0000-001",
            "0001-001-1d",
            "9999-365+1d",
            "1900-366",
            "2024-367",
            "2024-000",
            "2024-06",
            "2024-0 1",
            "2024-06日",
            "2024-0600",
            "2024-060-01",
            "2024-060+",
            "2024-060 to 2024-06",
            "end of 2024-060",
        ] {
            assert!(
                matches!(
                    parse_for_panel(&format!("date: {text}")),
                    (QueryMode::CalculatorHint(_), None)
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn week_dates_cross_years_and_round_trip_with_the_calendar() {
        for (week, day) in [
            ("2020-W53-5", "2021-01-01"),
            ("２０２５－Ｗ０１－１", "2024-12-30"),
            ("2026-w29-2", "2026-07-14"),
            ("0001-W01-1", "0001-01-01"),
            ("9999-W52-5", "9999-12-31"),
        ] {
            assert_eq!(parse_query(&format!("日期：{week}")), date(day), "{week}");
        }
        let today = NaiveDate::from_ymd_opt(2024, 12, 31).unwrap();
        for (text, result) in [
            ("this monday", "2024-12-30"),
            ("本周一", "2024-12-30"),
            ("这星期五", "2025-01-03"),
            ("last tue", "2024-12-24"),
            ("上周日", "2024-12-29"),
            ("next friday", "2025-01-10"),
            ("下星期天", "2025-01-12"),
            ("下周三减1个工作日", "2025-01-07"),
            ("周六", "2025-01-04"),
        ] {
            assert_eq!(
                evaluate(text, today, false),
                Ok((date(result), None)),
                "{text}"
            );
        }
        for (text, days) in [
            ("last mon to next mon", 14),
            ("本周一到下周三", 9),
            ("yesterday +1d to tomorrow -1d", 0),
            ("today to tomorrow +2d", 3),
            ("下周三加1个工作日至本周日", -4),
        ] {
            assert_eq!(
                evaluate(text, today, false),
                Ok((QueryMode::DateSpan(days), None)),
                "{text}"
            );
        }
    }

    #[test]
    fn explicit_shifts_apply_left_to_right_including_month_end_clamps() {
        for (text, result) in [
            ("date: 2024-01-31 +1mo +1wd", "2024-03-01"),
            (
                "日期：２０２４－０１－３１加１个月加１个工作日",
                "2024-03-01",
            ),
            ("date: 2024-01-31+1mo+1mo", "2024-03-29"),
            ("date: 2024-01-31 + 1 quarter", "2024-04-30"),
            ("日期：2024-05-31减1个季度", "2024-02-29"),
            ("date: 2024-02-29+1y-1d+1q", "2025-05-27"),
            ("date: 2020-W53-5 +1d+1w", "2021-01-09"),
        ] {
            assert_eq!(parse_query(text), date(result), "{text}");
            assert_eq!(parse_for_panel(text).0, date(result), "{text}");
        }
        assert_eq!(
            parse_query("date: 2020-W53-5 +1wd to 2021-W01-7 -1d"),
            QueryMode::DateSpan(5),
        );
        let pane = parse_for_panel("date:2024-01-31+1mo+1mo").1.unwrap();
        assert_eq!(pane.lines[3], "2 steps  ·  Last from 2024-02-29");
        let pane = parse_for_panel("date:2024-01-31+1q").1.unwrap();
        assert_eq!(pane.lines[3], "+1 quarter  ·  Last day of month");
    }

    #[test]
    fn calendar_boundaries_use_iso_weeks_and_calendar_months_quarters_and_years() {
        for (query, expected) in [
            ("date: start of week 2021-01-01", "2020-12-28"),
            ("日期：２０２０－Ｗ５３－５周末", "2021-01-03"),
            ("date: end of month 2024-02-14", "2024-02-29"),
            ("日期：１９００－０２－１４月底", "1900-02-28"),
            ("date: 2024-06-30 start of quarter", "2024-04-01"),
            ("日期：２０２４－０７－０１季度末", "2024-09-30"),
            ("date: start of year 2020-W53-5", "2021-01-01"),
            ("日期：９９９９－１２－０１年底", "9999-12-31"),
            ("date: 0001-01-01 start of week", "0001-01-01"),
            ("date: END OF MONTH 2024-02-14 +1wd", "2024-03-01"),
            ("date: 2024-01-15 +1mo end of month -1d", "2024-02-28"),
            ("日期：２０２４－０２－１４月末加１个工作日", "2024-03-01"),
        ] {
            assert_eq!(parse_query(query), date(expected), "{query}");
            assert_eq!(parse_for_panel(query).0, date(expected), "{query}");
        }
        let (_, details) = parse_for_panel("日期：2024-02-14月末");
        assert_eq!(details.unwrap().lines[3], "End of month");
    }

    #[test]
    fn monthly_weekdays_resolve_in_the_anchor_month_before_later_shifts() {
        for (query, expected) in [
            ("date: last Fri of month 2024-02-14", "2024-02-23"),
            ("date: 2nd Tuesday of month 2024-02-01", "2024-02-13"),
            ("日期：２０２４－０２－０１本月最后一个周五", "2024-02-23"),
            ("日期：２０２４－０２－０１第５个星期四", "2024-02-29"),
            (
                "ＤＡＴＥ：２０２４－０２－０１　５ＴＨ　ＴＨＵ　ＯＦ　ＭＯＮＴＨ",
                "2024-02-29",
            ),
            (
                "date: 2024-01-31 +1mo fifth Thu of the month +1wd",
                "2024-03-01",
            ),
            (
                "日期：２０２４－０１－３１加１个月本月第二个星期二",
                "2024-02-13",
            ),
            ("date: 2020-W53-5 first Monday of month", "2021-01-04"),
            ("date: 0001-01-01 1st Mon of month", "0001-01-01"),
            ("date: 9999-12-01 last Friday of month", "9999-12-31"),
        ] {
            assert_eq!(parse_query(query), date(expected), "{query}");
            assert_eq!(parse_for_panel(query).0, date(expected), "{query}");
        }
        let today = NaiveDate::from_ymd_opt(2024, 2, 14).unwrap();
        for (text, expected) in [
            ("last fri", date("2024-02-09")),
            ("last fri of month", date("2024-02-23")),
            ("这个月第三个周日", date("2024-02-18")),
            (
                "first fri of month to last fri of month",
                QueryMode::DateSpan(21),
            ),
            (
                "工作日本月第一个周五至本月最后一个周五",
                QueryMode::WeekdaySpan(15),
            ),
        ] {
            assert_eq!(evaluate(text, today, false), Ok((expected, None)), "{text}");
        }
        let (_, pane) = evaluate("3rd sat of month", today, true).unwrap();
        assert_eq!(pane.unwrap().lines[3], "Third Sat of month");
    }

    #[test]
    fn monthly_workdays_count_both_edges_and_stop_at_the_month_boundary() {
        for (query, expected) in [
            ("date: 3rd weekday of month 2024-06-15", "2024-06-05"),
            ("date: last workday of month 2024-03-01", "2024-03-29"),
            (
                "date: 2024-07-31 twenty-third business day of the month",
                "2024-07-31",
            ),
            (
                "date: 2024-01-31 +1mo 21st workday of month +1wd",
                "2024-03-01",
            ),
            ("日期：２０２４－０６－１５本月第３个工作日", "2024-06-05"),
            (
                "日期：本月第二十二个工作日２０２４－０７－１５",
                "2024-07-30",
            ),
            ("日期：2024-03-31最后一个工作日加１个工作日", "2024-04-01"),
            ("date: first weekday of month 0001-01-01", "0001-01-01"),
            ("date: last weekday of month 9999-12-01", "9999-12-31"),
        ] {
            assert_eq!(parse_query(query), date(expected), "{query}");
            assert_eq!(parse_for_panel(query).0, date(expected), "{query}");
        }
        let today = NaiveDate::from_ymd_opt(2024, 6, 15).unwrap();
        for (text, expected) in [
            ("本月最后一个工作日", date("2024-06-28")),
            ("这个月第二十个工作日", date("2024-06-28")),
            (
                "first weekday of month to last workday of month",
                QueryMode::DateSpan(25),
            ),
            (
                "工作日本月最后一个工作日至第一个工作日",
                QueryMode::WeekdaySpan(-19),
            ),
        ] {
            assert_eq!(evaluate(text, today, false), Ok((expected, None)), "{text}");
        }
        let (_, pane) = evaluate("11th weekday of month", today, true).unwrap();
        assert_eq!(
            pane.unwrap().lines[3],
            "11th workday of month  ·  Mon–Fri only"
        );
    }

    #[test]
    fn explicit_months_select_dates_before_shifts_and_ranges() {
        for (query, expected) in [
            ("date: start of 0001-01", "0001-01-01"),
            ("date: end of 9999-12", "9999-12-31"),
            ("date: end of 2024-02", "2024-02-29"),
            ("date: last Fri of 2024-02", "2024-02-23"),
            ("date: fifth Thursday of 2024-02", "2024-02-29"),
            ("date: 23rd business day of 2024-07", "2024-07-31"),
            ("date: last workday of 2024-03 +1wd", "2024-04-01"),
            ("date: 1st weekday of 2024-01-1d", "2023-12-31"),
            ("日期：２０２４年２月最后一个工作日", "2024-02-29"),
            ("日期：2024年02月第五个星期四", "2024-02-29"),
            ("日期：２０２４年３月初减１天", "2024-02-29"),
            ("日期：2100年2月末", "2100-02-28"),
            ("日期：2024年12月底加1天", "2025-01-01"),
        ] {
            assert_eq!(parse_query(query), date(expected), "{query}");
            assert_eq!(parse_for_panel(query).0, date(expected), "{query}");
        }
        for (query, expected) in [
            (
                "date: start of 2024-02 to end of 2024-02",
                QueryMode::DateSpan(28),
            ),
            (
                "日期：工作日2024年2月底至2024年2月初",
                QueryMode::WeekdaySpan(-20),
            ),
            ("date: end of 2020-12 to 2020-W53-5", QueryMode::DateSpan(1)),
            (
                "date: weekdays 2024-01-31 to last workday of 2024-02",
                QueryMode::WeekdaySpan(21),
            ),
        ] {
            assert_eq!(parse_query(query), expected, "{query}");
            assert_eq!(parse_for_panel(query).0, expected, "{query}");
        }
    }

    #[test]
    fn explicit_months_need_one_complete_selector_and_no_other_anchor() {
        for text in [
            "2024-02",
            "2024-02 +1d",
            "2024年2月",
            "2024年2月加1天",
            "end of 2024",
            "end of 2024-2",
            "start of 2024-002",
            "end of 0000-02",
            "end of 2024-00",
            "last fri of 2024-13",
            "last fri of 2024-02-29",
            "end of 2024-02-",
            "end of 2024-02-2",
            "end of 2024-W01-1",
            "end of month 2024-02",
            "end of next 2024-02",
            "last fri of 2024-02 tomorrow",
            "today start of 2024-02",
            "2024-02-14 end of 2024-03",
            "5th Fri of 2024-02",
            "21st weekday of 2024-06",
            "start of 0001-01 -1d",
            "end of 9999-12 +1d",
            "2024年13月底",
            "2024年0月初",
            "0000年1月底",
            "2024年+2月底",
            "2024年2月最后一个",
            "今天2024年2月底",
            "2024年2月底明天",
            "2024年2月末至2024年3月",
        ] {
            let query = format!("date: {text}");
            assert!(
                matches!(
                    parse_for_panel(&query),
                    (QueryMode::CalculatorHint(_), None)
                ),
                "{query}"
            );
        }
    }

    #[test]
    fn relative_periods_pick_calendar_edges_before_later_shifts() {
        for (query, expected) in [
            ("date: end of next month 2024-01-31", "2024-02-29"),
            ("date: start of last quarter 2024-01-15", "2023-10-01"),
            ("日期：２０２４－０１－３１下月底", "2024-02-29"),
            ("日期：上个月末２０２４－０３－３１", "2024-02-29"),
            ("日期：2024-12-31下个季度初", "2025-01-01"),
            ("日期：2024-01-31加1个月下季度末减1天", "2024-06-29"),
            ("date: 2024-02-29 end of next year -1d", "2025-12-30"),
            ("date: 2020-W53-5 start of this year", "2021-01-01"),
            ("date: 2020-W53-5 start of next week", "2021-01-04"),
            ("date: 9999-12-26 start of next week", "9999-12-27"),
            ("date: 9998-12-31 end of next year", "9999-12-31"),
            ("date: last workday of next month 2024-02-29", "2024-03-29"),
            ("日期：2024-03-31上个月第５个星期四", "2024-02-29"),
            ("date: 2024-03-31 last fri of last month", "2024-02-23"),
            (
                "date: 2024-12-31 first weekday of next month +1wd",
                "2025-01-02",
            ),
        ] {
            assert_eq!(parse_query(query), date(expected), "{query}");
            assert_eq!(parse_for_panel(query).0, date(expected), "{query}");
        }
        let today = NaiveDate::from_ymd_opt(2024, 1, 31).unwrap();
        for (text, expected) in [
            ("end of next month", date("2024-02-29")),
            ("下个月最后一个工作日", date("2024-02-29")),
            ("上周末", date("2024-01-28")),
            ("本周初", date("2024-01-29")),
            ("下周初", date("2024-02-05")),
            ("去年底", date("2023-12-31")),
            ("今年初", date("2024-01-01")),
            ("明年末", date("2025-12-31")),
            (
                "start of next month to end of next month",
                QueryMode::DateSpan(28),
            ),
            ("下月底至下月初", QueryMode::DateSpan(-28)),
            (
                "工作日下月最后一个工作日至下月第一个工作日",
                QueryMode::WeekdaySpan(-20),
            ),
        ] {
            assert_eq!(evaluate(text, today, false), Ok((expected, None)), "{text}");
        }
        let (_, pane) = evaluate("上季度末", today, true).unwrap();
        assert_eq!(pane.unwrap().lines[3], "End of last quarter");
    }

    #[test]
    fn implicit_boundaries_and_ranges_share_today() {
        let today = NaiveDate::from_ymd_opt(2024, 2, 28).unwrap();
        for (text, expected) in [
            ("本月末", date("2024-02-29")),
            ("这周初", date("2024-02-26")),
            ("季末", date("2024-03-31")),
            ("start of year", date("2024-01-01")),
            ("end of month tomorrow +1d", date("2024-03-01")),
            ("start of week to end of week", QueryMode::DateSpan(6)),
            ("季末至季初", QueryMode::DateSpan(-90)),
            ("本月初到月末加1天", QueryMode::DateSpan(29)),
        ] {
            assert_eq!(evaluate(text, today, false), Ok((expected, None)), "{text}");
        }
    }

    #[test]
    fn incomplete_invalid_and_out_of_range_queries_only_offer_a_hint() {
        assert_eq!(
            parse_query("date: 2025-02-29"),
            QueryMode::CalculatorHint("Check the month and day")
        );
        for text in [
            "",
            "tom",
            "5th fri of month 2024-02-14",
            "２０２４－０２－０１本月第五个周五",
            "2024-02-01第五个周五加1天",
            "last fri of month 2024-02-30",
            "last fri of",
            "1th sat of month",
            "2st tue of month",
            "0th thu of month",
            "6th sun of month",
            "3rd fri of months",
            "3rd fri of month2024-01-01",
            "2024-01-013rd fri of month",
            "2024-01-01 first mon of month end of month",
            "本月第六个星期天",
            "本月第０个工作日",
            "第01个工作日",
            "本月第二十四个工作日",
            "2024-06-01第21个工作日减1天",
            "0th weekday of month",
            "11st weekday of month",
            "22th workday of month",
            "24th weekday of month",
            "last weekday of",
            "first business days of month",
            "last workday of month 2024-02-30",
            "workdays today to 21st weekday of month 2024-06-15",
            "最后一个周",
            "today +",
            "start of",
            "end of next",
            "start of last quarters",
            "end of nextmonth",
            "end of next month2024-02-01",
            "start of last next year",
            "last workday of next week",
            "5th fri of next month 2024-01-31",
            "end of next month 2024-02-30",
            "0001-01-31上月底",
            "start of last quarter 0001-01-01",
            "9999-12-31下月第一个工作日",
            "9999-12-26 end of next week",
            "下个月",
            "下个年末",
            "上本月末",
            "上季度末下月初",
            "上个月末至下个",
            "end of month 2024-02-30",
            "end of months",
            "start of year end of year",
            "todayend of week",
            "今天月末月初",
            "9999-12-31周末",
            "end of week 9999-12-31 -1w",
            "end of month to",
            "start of quarter +1",
            "月末减",
            "today+2",
            "today - 1.5 weeks",
            "today+1 mont",
            "today+1.2y",
            "today+1year 2months",
            "today-1 work",
            "今天加1个",
            "今天加1个星",
            "明天减1个工作",
            "明天减1工作",
            "0001-01-01-1mo",
            "9999-12-31+1y",
            "0001-01-01-1wd",
            "9999-12-31+1weekday",
            "0001-01-01+2608615wd",
            "9999-12-31-2608615wd",
            "today+4294967295mo",
            "today-4294967295y",
            "today+357913942years",
            "today-4294967295wd",
            "today+4294967296wd",
            "today+1d+1",
            "today+1d++1w",
            "today+1d+",
            "2020-W53-0",
            "2020-W53-8",
            "2020-W5-1",
            "2021-W53-1",
            "9999-W52-6",
            "0000-W01-1",
            "2024-W01-1foo",
            "next",
            "this mo",
            "last monsoon",
            "上周",
            "下星期八",
            "今天加1个季度减",
            "0001-01-01-1d+1d",
            "9999-12-31+1d-1d",
            "today+4294967295q",
            "1900-02-29",
            "2026-9-01",
            "2026-09-1 ",
            "2026-09-011",
            "0000-12-31",
            "0001-01-01-1d",
            "9999-12-31+1d",
            "today+4294967295w",
            "today+9999999999999999999999d",
            "today to",
            "today to tomorrow +2",
            "todaytoday",
            "today to today to today",
            "weekdays",
            "weekdays today",
            "weekdays today to",
            "weekdays2024-03-01 to 2024-03-04",
            "weekdays today to tomorrow to next mon",
            "workdays today to 2025-02-29",
            "business days today +1 to tomorrow",
            "工作日到明天",
            "工作日今天至",
            "工作日月末到年初加",
            "工作日0001-01-01减1天至今天",
            "今天到明",
            "今天; echo",
            "2026-09-文",
            "2026-0日-01",
        ] {
            let (mode, details) = parse_for_panel(&format!("date:{text}"));
            assert!(matches!(mode, QueryMode::CalculatorHint(_)), "{text}");
            assert!(details.is_none());
        }
        let oversized = format!("date:today+{}1d", "0".repeat(MAX_EXPRESSION_CHARS));
        assert!(matches!(
            parse_query(&oversized),
            QueryMode::CalculatorHint(_)
        ));
    }

    #[test]
    fn dates_leave_unscoped_queries_and_explicit_providers_alone() {
        for text in ["date", "日期", "today", "tomorrow", "update:today"] {
            assert_eq!(parse_query(text), QueryMode::Search(text.into()));
        }
        assert_eq!(parse_query("2026-09-01"), QueryMode::Answer(2016.0));
        assert_eq!(
            parse_query("apps:date:today"),
            QueryMode::Apps("date:today".into())
        );
        assert_eq!(
            parse_query("/日期：明天"),
            QueryMode::Windows("日期：明天".into())
        );
    }
}
