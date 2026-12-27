//! Calendar arithmetic is opt-in. A plain 2026-09-01 remains subtraction,
//! and "date" without a colon remains an ordinary launcher query.

use super::{CalculationDetails, MAX_EXPRESSION_CHARS, QueryMode, math_char};
use chrono::{Datelike, Days, Local, Months, NaiveDate, Weekday};

const DATE_HINT: &str = "Try today, tomorrow or YYYY-MM-DD";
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
    let text: String = text.trim().chars().map(date_char).collect();
    if text.is_empty() {
        return Some((
            QueryMode::CalculatorHint("Try today + 1 month or YYYY-MM-DD - 5 weekdays"),
            None,
        ));
    }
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
    let offset = read_offset(rest)?;
    let date = offset.apply(start)?;
    Ok((
        QueryMode::Date(date),
        explain.then(|| date_details(date, start, today, offset)),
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

#[derive(Clone, Copy)]
enum Offset {
    Days(i64),
    Months(i64),
    Years(i64),
    Weekdays(i64),
}

fn read_offset(text: &str) -> Result<Offset, &'static str> {
    if text.is_empty() {
        return Ok(Offset::Days(0));
    }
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
    Ok(match unit.trim_start() {
        "day" | "days" | "d" | "天" | "日" => Offset::Days(n),
        "week" | "weeks" | "w" | "周" | "星期" | "个星期" => Offset::Days(n * 7),
        "month" | "months" | "mo" | "月" | "个月" => Offset::Months(n),
        "year" | "years" | "y" | "yr" | "年" => Offset::Years(n),
        "weekday" | "weekdays" | "wd" | "workday" | "workdays" | "business day"
        | "business days" | "工作日" | "个工作日" => Offset::Weekdays(n),
        _ => return Err(OFFSET_HINT),
    })
}

impl Offset {
    fn apply(self, start: NaiveDate) -> Result<NaiveDate, &'static str> {
        let delta = match self {
            Self::Days(0) => return Ok(start),
            Self::Days(n) => return shift(start, n),
            Self::Weekdays(n) => return shift(start, weekday_delta(start.weekday(), n)),
            Self::Months(n) => n,
            Self::Years(n) => n * 12,
        };
        // Jump directly to the destination. January 31 + 2 months must
        // reach March 31 even though February would clamp the day.
        let months = Months::new(delta.unsigned_abs().try_into().map_err(|_| RANGE_HINT)?);
        checked_date(if delta >= 0 {
            start.checked_add_months(months)
        } else {
            start.checked_sub_months(months)
        })
    }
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

fn date_details(
    date: NaiveDate,
    start: NaiveDate,
    today: NaiveDate,
    shift: Offset,
) -> CalculationDetails {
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
    let detail = match shift {
        Offset::Days(_) => None,
        Offset::Months(n) => Some((n, "month", ending)),
        Offset::Years(n) => Some((n, "year", ending)),
        Offset::Weekdays(n) => Some((n, "weekday", "  ·  Mon–Fri only")),
    };
    if let Some((n, unit, note)) = detail {
        let plural = if n.abs() == 1 { "" } else { "s" };
        lines.push(format!("{n:+} {unit}{plural}{note}"));
    }
    CalculationDetails {
        heading: "Calendar",
        caption: date.format("ISO week %G-W%V").to_string(),
        lines,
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
