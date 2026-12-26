//! Calendar arithmetic is opt-in. A plain 2026-09-01 remains subtraction,
//! and "date" without a colon remains an ordinary launcher query.

use super::{CalculationDetails, MAX_EXPRESSION_CHARS, QueryMode, math_char};
use chrono::{Datelike, Days, Local, NaiveDate};

const DATE_HINT: &str = "Try today, tomorrow or YYYY-MM-DD";
const OFFSET_HINT: &str = "Try + 3 days, - 2w or to tomorrow";
const RANGE_HINT: &str = "Use a year from 0001 to 9999";

pub(super) fn parse(query: &str, explain: bool) -> Option<(QueryMode, Option<CalculationDetails>)> {
    let (prefix, text) = query.split_once([':', '：'])?;
    if !prefix.eq_ignore_ascii_case("date") && prefix != "日期" {
        return None;
    }
    if query.chars().nth(MAX_EXPRESSION_CHARS).is_some() {
        return Some((QueryMode::CalculatorHint("Date query too long"), None));
    }
    let text: String = text
        .trim()
        .chars()
        .map(math_char)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    // Both ends of a range share one snapshot of the local day.
    Some(
        evaluate(&text, Local::now().date_naive(), explain)
            .unwrap_or_else(|reason| (QueryMode::CalculatorHint(reason), None)),
    )
}

fn evaluate(
    text: &str,
    today: NaiveDate,
    explain: bool,
) -> Result<(QueryMode, Option<CalculationDetails>), &'static str> {
    let (start, tail) = read_date(text, today)?;
    let rest = tail.trim_start();
    let end = rest.strip_prefix(['到', '至']).or_else(|| {
        rest.strip_prefix("to").filter(|s| {
            tail.starts_with(char::is_whitespace)
                && (s.is_empty() || s.starts_with(char::is_whitespace))
        })
    });
    if let Some(end) = end {
        let (end, "") = read_date(end.trim_start(), today)? else {
            return Err("Try today to tomorrow");
        };
        let days = (end - start).num_days();
        return Ok((
            QueryMode::DateSpan(days),
            explain.then(|| span_details(start, end, days)),
        ));
    }
    let date = if rest.is_empty() {
        start
    } else {
        offset(start, rest)?
    };
    Ok((
        QueryMode::Date(date),
        explain.then(|| date_details(date, start, today)),
    ))
}

pub(super) fn read_date(text: &str, today: NaiveDate) -> Result<(NaiveDate, &str), &'static str> {
    for (english, chinese, delta) in [
        ("today", "今天", 0),
        ("tomorrow", "明天", 1),
        ("yesterday", "昨天", -1),
    ] {
        if let Some(tail) = text
            .strip_prefix(english)
            .or_else(|| text.strip_prefix(chinese))
        {
            return Ok((shift(today, delta)?, tail));
        }
    }
    // Chrono also accepts unpadded numbers and signs. Require an exact
    // four-digit year and two-digit fields so a partial edit cannot copy.
    let (raw, tail) = text.split_at_checked(10).ok_or(DATE_HINT)?;
    if !raw.bytes().enumerate().all(|(i, b)| match i {
        4 | 7 => b == b'-',
        _ => b.is_ascii_digit(),
    }) {
        return Err(DATE_HINT);
    }
    if raw.starts_with("0000") {
        return Err(RANGE_HINT);
    }
    Ok((raw.parse().map_err(|_| "Check the month and day")?, tail))
}

fn offset(start: NaiveDate, text: &str) -> Result<NaiveDate, &'static str> {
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
    let multiplier = match unit.trim_start() {
        "day" | "days" | "d" | "天" | "日" => 1,
        "week" | "weeks" | "w" | "周" | "星期" => 7,
        _ => return Err(OFFSET_HINT),
    };
    shift(start, sign * i64::from(count) * multiplier)
}

// Calendar days are independent of local DST transitions.
fn shift(start: NaiveDate, delta: i64) -> Result<NaiveDate, &'static str> {
    let days = Days::new(delta.unsigned_abs());
    if delta >= 0 {
        start.checked_add_days(days)
    } else {
        start.checked_sub_days(days)
    }
    .filter(|date| (1..=9999).contains(&date.year()))
    .ok_or(RANGE_HINT)
}

fn date_details(date: NaiveDate, start: NaiveDate, today: NaiveDate) -> CalculationDetails {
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
    CalculationDetails {
        heading: "Calendar",
        caption: date.format("ISO week %G-W%V").to_string(),
        lines: vec![
            date.format("%A, %B %-d").to_string(),
            format!("Day {} of {length}  ·  Q{}", date.ordinal(), date.quarter()),
            context,
        ],
    }
}

fn span_details(start: NaiveDate, end: NaiveDate, days: i64) -> CalculationDetails {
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
            start.format("%a  %F  ·  %G-W%V").to_string(),
            end.format("%a  %F  ·  %G-W%V").to_string(),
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
            ("今天减2周", date("2024-02-14")),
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
    fn incomplete_invalid_and_out_of_range_queries_only_offer_a_hint() {
        assert_eq!(
            parse_query("date: 2025-02-29"),
            QueryMode::CalculatorHint("Check the month and day")
        );
        for text in [
            "",
            "tom",
            "today +",
            "today+2",
            "today - 1.5 weeks",
            "today+1 month",
            "today+1d+1w",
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
            "today to tomorrow +2d",
            "todaytoday",
            "today to today to today",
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
