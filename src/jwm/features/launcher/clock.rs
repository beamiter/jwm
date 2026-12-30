//! Offline clock queries. Resolve every city from a single instant so
//! midnight, a DST transition or a slow edit cannot split the answer.
use super::{CalculationDetails, MAX_EXPRESSION_CHARS, QueryMode, dates, math_char};
use crate::backend::api::ClockAnswer;
use chrono::{DateTime, Datelike, FixedOffset, LocalResult, NaiveTime, TimeZone, Utc};
use chrono_tz::{TZ_VARIANTS, Tz};

const EXAMPLE: &str = "Try 5:30pm London to Tokyo, Paris";
const ZONE: &str = "Use a city, IANA zone or UTC+05:30";
const CLOCK: &str = "Try 17:30, 5:30 pm, noon or midnight";
const YEARS: &str = "Use a date from 1970 to 2099";

pub(super) fn parse(query: &str, explain: bool) -> Option<(QueryMode, Option<CalculationDetails>)> {
    let text = super::time_query_body(query)?;
    if query.chars().nth(MAX_EXPRESSION_CHARS).is_some() {
        return Some((QueryMode::CalculatorHint("Time query too long"), None));
    }
    let mut normalized = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.extend(word.chars().map(|c| math_char(c).to_ascii_lowercase()));
    }
    Some(
        evaluate(&normalized, Utc::now(), explain)
            .unwrap_or_else(|reason| (QueryMode::CalculatorHint(reason), None)),
    )
}

fn checked_time(dt: DateTime<FixedOffset>) -> Result<DateTime<FixedOffset>, &'static str> {
    if (1970..=2099).contains(&dt.year()) && dt.offset().local_minus_utc() % 60 == 0 {
        Ok(dt)
    } else {
        Err(YEARS)
    }
}

impl ClockAnswer {
    /// A local day need not last 24 hours. Resolve only the destination
    /// date in the source city. The displayed offset already disambiguates
    /// the starting instant, even if an arrow step landed in a fold.
    pub(crate) fn meeting_day_minutes(&self, days: i32) -> Option<i32> {
        let start = self.time.and_local_timezone(self.offset).single()?;
        let local = self
            .time
            .checked_add_signed(chrono::TimeDelta::try_days(i64::from(days))?)?;
        let next = match self.time_zone {
            Some(zone) => zone.from_local_datetime(&local).single()?.fixed_offset(),
            None => self.offset.from_local_datetime(&local).single()?,
        };
        let elapsed = checked_time(next).ok()? - start;
        i32::try_from(elapsed.num_minutes()).ok()
    }

    /// Shift the common instant, never an individual wall clock. This also
    /// makes the two occurrences of a repeated local time reversible.
    pub(crate) fn shift_meeting(rows: &[Self], minutes: i32) -> Option<std::sync::Arc<[Self]>> {
        let source = rows.first()?;
        let instant = source
            .time
            .and_local_timezone(source.offset)
            .single()?
            .to_utc()
            .checked_add_signed(chrono::TimeDelta::minutes(i64::from(minutes)))?;
        rows.iter()
            .map(|row| {
                let next = match row.time_zone {
                    Some(zone) => instant.with_timezone(&zone).fixed_offset(),
                    None => instant.with_timezone(&row.offset),
                };
                let dt = checked_time(next).ok()?;
                Some(Self {
                    time: dt.naive_local(),
                    offset: *dt.offset(),
                    ..row.clone()
                })
            })
            .collect()
    }

    /// Compact cards and text fallbacks must convey a day boundary even
    /// when there is no space for the full date or UTC offset.
    pub(crate) fn short_time(&self, source: &Self) -> String {
        let day = (self.time.date() - source.time.date()).num_days();
        let clock = self.time.format("%H:%M");
        if day == 0 {
            clock.to_string()
        } else {
            format!("{clock} {day:+}d")
        }
    }
}

enum Zone {
    Named(Tz, String),
    Offset(FixedOffset),
}

impl Zone {
    fn parse(text: &str) -> Result<Self, &'static str> {
        let input = text.trim();
        if input.is_empty() {
            return Err(EXAMPLE);
        }
        if matches!(input, "utc" | "gmt" | "协调世界时") {
            return Ok(Self::Offset(FixedOffset::east_opt(0).unwrap()));
        }
        if let Some(raw) = input
            .strip_prefix("utc")
            .or_else(|| input.strip_prefix("gmt"))
        {
            return offset(raw).map(Self::Offset).ok_or(ZONE);
        }
        let (key, display) = match input {
            "beijing" | "北京" => ("Asia/Shanghai", Some("Beijing")),
            "深圳" | "shenzhen" => ("Asia/Shanghai", Some("Shenzhen")),
            "广州" | "guangzhou" => ("Asia/Shanghai", Some("Guangzhou")),
            "上海" => ("Asia/Shanghai", None),
            "香港" => ("Asia/Hong_Kong", None),
            "台北" => ("Asia/Taipei", None),
            "东京" => ("Asia/Tokyo", None),
            "新加坡" => ("Asia/Singapore", None),
            "首尔" => ("Asia/Seoul", None),
            "孟买" | "mumbai" => ("Asia/Kolkata", Some("Mumbai")),
            "新德里" | "new delhi" => ("Asia/Kolkata", Some("New Delhi")),
            "迪拜" => ("Asia/Dubai", None),
            "悉尼" => ("Australia/Sydney", None),
            "奥克兰" => ("Pacific/Auckland", None),
            "伦敦" => ("Europe/London", None),
            "巴黎" => ("Europe/Paris", None),
            "柏林" => ("Europe/Berlin", None),
            "莫斯科" => ("Europe/Moscow", None),
            "纽约" | "nyc" => ("America/New_York", None),
            "芝加哥" => ("America/Chicago", None),
            "洛杉矶" => ("America/Los_Angeles", None),
            "旧金山" | "san francisco" => ("America/Los_Angeles", Some("San Francisco")),
            "西雅图" | "seattle" => ("America/Los_Angeles", Some("Seattle")),
            "多伦多" => ("America/Toronto", None),
            "温哥华" => ("America/Vancouver", None),
            // These cities also have old IANA links with the same final
            // path component. Prefer zone.tab's canonical location.
            "istanbul" | "伊斯坦布尔" => ("Europe/Istanbul", None),
            "nicosia" | "尼科西亚" => ("Asia/Nicosia", None),
            "indianapolis" => ("America/Indiana/Indianapolis", None),
            "louisville" => ("America/Kentucky/Louisville", None),
            "buenos aires" | "buenos_aires" | "布宜诺斯艾利斯" => {
                ("America/Argentina/Buenos_Aires", None)
            }
            "catamarca" => ("America/Argentina/Catamarca", None),
            "cordoba" => ("America/Argentina/Cordoba", None),
            "jujuy" => ("America/Argentina/Jujuy", None),
            "mendoza" => ("America/Argentina/Mendoza", None),
            _ => (input, None),
        };
        // Match full names or a unique city. Do not infer a zone from
        // an abbreviation such as CST or from a partial search string.
        let key = key.replace(' ', "_");
        let mut matches = TZ_VARIANTS.iter().copied().filter(|zone| {
            let name = zone.name();
            let Some((_, city)) = name.rsplit_once('/') else {
                return false;
            };
            name.eq_ignore_ascii_case(&key)
                || (!name.starts_with("Etc/") && city.eq_ignore_ascii_case(&key))
        });
        let zone = matches.next().ok_or(ZONE)?;
        if matches.next().is_some() {
            return Err("Use a full zone, e.g. Europe/London");
        }
        let name = zone.name();
        // IANA Etc/GMT signs are opposite those of a UTC offset.
        // Keep the region visible so Etc/GMT+8 is never labelled GMT+8.
        let city = display.unwrap_or_else(|| {
            if name.starts_with("Etc/") {
                name
            } else {
                name.rsplit_once('/').map_or(name, |(_, city)| city)
            }
        });
        Ok(Self::Named(zone, city.replace('_', " ")))
    }

    fn at(&self, utc: DateTime<Utc>) -> DateTime<FixedOffset> {
        match self {
            Self::Named(zone, _) => utc.with_timezone(zone).fixed_offset(),
            Self::Offset(offset) => utc.with_timezone(offset),
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Named(_, name) => name.clone(),
            Self::Offset(offset) if offset.local_minus_utc() == 0 => "UTC".into(),
            Self::Offset(offset) => format!("UTC{offset}"),
        }
    }

    fn resolve(
        &self,
        date: Option<dates::DateSpec>,
        time: NaiveTime,
        now: DateTime<Utc>,
    ) -> Result<DateTime<FixedOffset>, &'static str> {
        let today = self.at(now).date_naive();
        let date = match date {
            Some(spec) => spec.resolve(today)?,
            None => today,
        };
        if !(1970..=2099).contains(&date.year()) {
            return Err(YEARS);
        }
        let local = date.and_time(time);
        let result = match self {
            Self::Named(zone, _) => zone.from_local_datetime(&local).map(|dt| dt.fixed_offset()),
            Self::Offset(offset) => offset.from_local_datetime(&local),
        };
        match result {
            LocalResult::Single(value) => Ok(value),
            LocalResult::None => Err("Skipped hour · choose another time"),
            LocalResult::Ambiguous(_, _) => Err("Repeated hour · specify UTC offset"),
        }
    }
}

fn word(text: &str) -> (&str, &str) {
    text.split_once(' ').unwrap_or((text, ""))
}

/// Leave the source zone intact, including multiword names. A separate
/// AM/PM must be a whole word so "9:30 America/New_York" stays 24-hour.
fn read_clock(text: &str) -> Result<(Option<NaiveTime>, &str), &'static str> {
    let (first, rest) = word(text);
    let (raw, pm, place) = if let Some(tail) = text
        .strip_prefix("上午")
        .or_else(|| text.strip_prefix("下午"))
    {
        let (raw, place) = word(tail.trim_start());
        let raw = match raw.strip_suffix(['点', '时']) {
            Some(hour) if !hour.contains(':') => hour,
            _ => raw,
        };
        (raw, Some(text.starts_with("下午")), place)
    } else if matches!(first, "noon" | "中午" | "正午") {
        ("12:00", None, rest)
    } else if matches!(first, "midnight" | "午夜") {
        ("00:00", None, rest)
    } else if matches!(first, "now" | "现在") {
        return Ok((None, rest));
    } else if !first.starts_with(|c: char| c.is_ascii_digit()) {
        return Ok((None, text));
    } else if let Some(raw) = first
        .strip_suffix("am")
        .or_else(|| first.strip_suffix("pm"))
    {
        (raw, Some(first.ends_with("pm")), rest)
    } else if let (marker @ ("am" | "pm"), place) = word(rest) {
        (first, Some(marker == "pm"), place)
    } else {
        (first, None, rest)
    };
    // Only a 12-hour marker makes a missing minute field unambiguous.
    let pair = raw.split_once(':').or_else(|| pm.map(|_| (raw, "00")));
    let (mut hour, minute) = pair.and_then(read_pair).ok_or(CLOCK)?;
    if let Some(pm) = pm {
        if !(1..=12).contains(&hour) {
            return Err(CLOCK);
        }
        hour = hour % 12 + if pm { 12 } else { 0 };
    }
    let time = NaiveTime::from_hms_opt(hour, minute, 0).ok_or(CLOCK)?;
    Ok((Some(time), place))
}

// Strict minute precision avoids a plausible answer while typing 09:3.
fn read_pair((hour, minute): (&str, &str)) -> Option<(u32, u32)> {
    if !(1..=2).contains(&hour.len())
        || minute.len() != 2
        || !hour
            .bytes()
            .chain(minute.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let minute: u32 = minute.parse().ok()?;
    (minute < 60).then_some((hour.parse().ok()?, minute))
}

fn offset(raw: &str) -> Option<FixedOffset> {
    let sign = match raw.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let raw = &raw[1..];
    let (hour, minute) = read_pair(raw.split_once(':').unwrap_or((raw, "00")))?;
    let total = hour * 60 + minute;
    if total > 14 * 60 {
        return None;
    }
    FixedOffset::east_opt(sign * total as i32 * 60)
}

fn evaluate(
    text: &str,
    now: DateTime<Utc>,
    explain: bool,
) -> Result<(QueryMode, Option<CalculationDetails>), &'static str> {
    let pair = text
        .split_once(" to ")
        .or_else(|| text.split_once("->"))
        .or_else(|| text.split_once(['→', '到', '至']));
    // A plain list compares current times. An explicit "to" additionally
    // lets the first city specify the wall clock for a scheduled meeting.
    let separators = [',', '、'];
    let (source, start, destinations) = if let Some((from, to)) = pair {
        let from = from.trim();
        let first = word(from).0;
        let (date, clock) = match dates::read_date(from) {
            Ok((date, tail)) => (Some(date), tail.strip_prefix(' ').ok_or(CLOCK)?),
            // A malformed numeric date still needs a date hint. A time
            // without a date and offsets such as UTC-05 remain valid.
            Err(reason)
                if reason != dates::DATE_HINT
                    || first.starts_with(|c: char| c.is_ascii_digit()) && first.contains('-') =>
            {
                return Err(reason);
            }
            Err(_) => (None, from),
        };
        let (time, place) = read_clock(clock)?;
        let source = Zone::parse(place)?;
        let start = match time {
            Some(time) => source.resolve(date, time, now)?,
            None if date.is_none() => source.at(now),
            None => return Err(CLOCK),
        };
        (source, start, to)
    } else {
        let places = text
            .strip_prefix("now ")
            .or_else(|| text.strip_prefix("现在 "))
            .unwrap_or(text);
        let (from, rest) = places.split_once(separators).unwrap_or(("utc", places));
        let source = Zone::parse(from)?;
        let start = source.at(now);
        (source, start, rest)
    };
    checked_time(start)?;
    let mut places = destinations.split(separators);
    let dest = Zone::parse(places.next().ok_or(EXAMPLE)?)?;
    let end = checked_time(dest.at(start.to_utc()))?;
    let answer = |zone: &Zone, dt: DateTime<FixedOffset>| ClockAnswer {
        city: zone.name(),
        time_zone: match zone {
            Zone::Named(id, _) => Some(*id),
            Zone::Offset(_) => None,
        },
        time: dt.naive_local(),
        offset: *dt.offset(),
    };
    if text.contains(separators) {
        let mut rows = vec![answer(&source, start), answer(&dest, end)];
        for place in places {
            if rows.len() == 6 {
                return Err("Compare up to six cities");
            }
            let zone = Zone::parse(place)?;
            rows.push(answer(&zone, checked_time(zone.at(start.to_utc()))?));
        }
        return Ok((QueryMode::Meeting(rows.into()), None));
    }
    let details = explain.then(|| {
        let delta = (end.offset().local_minus_utc() - start.offset().local_minus_utc()) / 60;
        let minutes = delta.abs() % 60;
        let caption = if delta == 0 {
            "Same time".into()
        } else {
            let direction = if delta > 0 { "ahead" } else { "behind" };
            let hours = delta.abs() / 60;
            if minutes == 0 {
                format!("{hours}h {direction}")
            } else if hours == 0 {
                format!("{minutes}m {direction}")
            } else {
                format!("{hours}h {minutes}m {direction}")
            }
        };
        let day = match (end.date_naive() - start.date_naive()).num_days() {
            -2 => "Two days earlier",
            -1 => "Previous day",
            0 => "Same day",
            1 => "Next day",
            _ => "Two days later",
        };
        let origin = match source {
            Zone::Named(_, name) => format!("{name}   ·   UTC{}", start.offset()),
            _ => source.name(),
        };
        CalculationDetails {
            heading: "Time difference",
            caption,
            lines: vec![
                origin,
                start.format("%a, %b %-d %Y   ·   %H:%M").to_string(),
                format!("{}   ·   {day}", dest.name()),
                end.format("%a, %b %-d %Y   ·   %H:%M").to_string(),
            ],
        }
    });
    Ok((QueryMode::WorldTime(answer(&dest, end)), details))
}

#[cfg(test)]
mod tests {
    use super::super::{parse_for_panel, parse_query};
    use super::*;

    fn value(query: &str) -> (ClockAnswer, CalculationDetails) {
        let (mode, details) = parse_for_panel(query);
        assert_eq!(parse_query(query), mode);
        let QueryMode::WorldTime(answer) = mode else {
            panic!("invalid query {query}: {mode:?}")
        };
        (answer, details.unwrap())
    }

    #[test]
    fn clock_converts_named_cities_and_iana_ids_across_summer_time() {
        for (query, expected, offset) in [
            (
                "time: 2026-01-22 9:00 London to New York",
                "2026-01-22 04:00",
                "-05:00",
            ),
            (
                "time: 2026-03-18 09:00 London to New York",
                "2026-03-18 05:00",
                "-04:00",
            ),
            (
                "TIME: 2026-07-14 09:00 Europe/London TO Asia/Shanghai",
                "2026-07-14 16:00",
                "+08:00",
            ),
            (
                "时间：２０２４－０２－２９ ２３：４５ 北京到东京",
                "2024-03-01 00:45",
                "+09:00",
            ),
            (
                "时区: 2024-01-01 00:01 东京至纽约",
                "2023-12-31 10:01",
                "-05:00",
            ),
            (
                "time: 2024-12-31   19:00   UTC->UTC+05:45",
                "2025-01-01 00:45",
                "+05:45",
            ),
            (
                "time: 2024-03-13 23:00 UTC−03:30 → UTC+8",
                "2024-03-14 10:30",
                "+08:00",
            ),
            (
                "time: 2025-11-02 01:30 UTC-04:00 to UTC",
                "2025-11-02 05:30",
                "+00:00",
            ),
            (
                "time: 2025-11-02 01:30 UTC-05 to UTC",
                "2025-11-02 06:30",
                "+00:00",
            ),
        ] {
            let (answer, _) = value(query);
            assert_eq!(
                answer.time.format("%F %H:%M").to_string(),
                expected,
                "{query}"
            );
            assert_eq!(answer.offset.to_string(), offset, "{query}");
        }
        let (answer, details) = value("time: 2026-07-14 17:30 San Francisco to Beijing");
        assert_eq!(answer.city, "Beijing");
        assert_eq!(details.caption, "15h ahead");
        assert!(details.lines[0].contains("San Francisco"));
        assert!(details.lines[2].contains("Next day"));
        assert!(details.lines[3].ends_with("08:30"));
    }

    #[test]
    fn marked_hours_and_named_times_match_the_same_24_hour_clock_and_preview() {
        for (input, clock) in [
            ("12am", "00:00"),
            ("12:05 AM", "00:05"),
            ("midnight", "00:00"),
            ("午夜", "00:00"),
            ("12 pm", "12:00"),
            ("12:45pm", "12:45"),
            ("noon", "12:00"),
            ("中午", "12:00"),
            ("正午", "12:00"),
            ("5pm", "17:00"),
            ("05:30 Pm", "17:30"),
            ("０５：３０　ＰＭ", "17:30"),
            ("上午 １２：０５", "00:05"),
            ("下午１２点", "12:00"),
            ("上午9时", "09:00"),
            ("下午 5", "17:00"),
        ] {
            let query = |time| format!("time: 2026-07-14 {time} San Francisco to Tokyo");
            assert_eq!(value(&query(input)), value(&query(clock)), "{input}");
        }
        let (answer, details) = value("时间：２０２６－０７－１４ 下午５：３０ 北京到东京");
        assert_eq!(
            answer.time.format("%F %H:%M").to_string(),
            "2026-07-14 18:30"
        );
        assert!(details.lines[1].ends_with("17:30"));
        let (answer, _) = value("time: 2026-07-14 9:30 America/New_York to UTC");
        assert_eq!(answer.time.format("%H:%M").to_string(), "13:30");
        let (answer, _) = value("time: 2026-07-14 9:30 Amsterdam to UTC");
        assert_eq!(answer.time.format("%H:%M").to_string(), "07:30");
    }

    #[test]
    fn every_marked_hour_maps_to_one_hour_in_the_source_day() {
        for hour in 0..24 {
            let marker = if hour < 12 { "am" } else { "pm" };
            let prefix = if hour < 12 { "上午" } else { "下午" };
            let h = (hour + 11) % 12 + 1;
            for text in [
                format!("{h}:59{marker} new york"),
                format!("{h}:59 {marker} new york"),
                format!("{prefix}{h}:59 new york"),
            ] {
                assert_eq!(
                    read_clock(&text),
                    Ok((NaiveTime::from_hms_opt(hour, 59, 0), "new york")),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn meeting_uses_one_source_instant_and_retains_query_order() {
        let q = "time: 2026-07-14 17:30 San Francisco to Tokyo, London, Beijing";
        let mode = parse_query(q);
        let cjk = "时间：２０２６－０７－１４ １７：３０ 旧金山到东京、伦敦，北京";
        assert_eq!(mode, parse_query(cjk));
        for query in [
            "time: 2026-07-14 5:30 PM San Francisco to Tokyo, London, Beijing",
            "时间：２０２６－０７－１４ 下午５：３０ 旧金山到东京、伦敦，北京",
        ] {
            assert_eq!(parse_for_panel(query), (mode.clone(), None), "{query}");
        }
        let QueryMode::Meeting(rows) = mode else {
            panic!("{q}")
        };
        assert_eq!(rows.len(), 4);
        let now = Utc.with_ymd_and_hms(2026, 7, 15, 0, 30, 0).unwrap();
        for (row, name) in rows
            .iter()
            .zip(["San Francisco", "Tokyo", "London", "Beijing"])
        {
            assert_eq!(row.city, name);
            assert_eq!(
                row.time.and_local_timezone(row.offset).unwrap().to_utc(),
                now
            );
        }
        let (current, _) = evaluate("san francisco,tokyo,london,beijing", now, false).unwrap();
        assert_eq!(current, QueryMode::Meeting(rows));
    }

    #[test]
    fn meeting_accounts_for_date_lines_and_both_occurrences_of_a_repeated_hour() {
        for (utc, expected) in [("05:30", "-04:00"), ("06:30", "-05:00")] {
            let q = format!("time: 2025-11-02 {utc} UTC to New York, UTC+05:45");
            let QueryMode::Meeting(rows) = parse_query(&q) else {
                panic!("{q}")
            };
            assert_eq!(rows[1].time.format("%H:%M").to_string(), "01:30");
            assert_eq!(rows[1].offset.to_string(), expected);
            assert_eq!(rows[2].offset.to_string(), "+05:45");
        }
        let q = "time: 2027-01-01 01:30 UTC+14 to UTC-14, UTC, Tokyo, New York, Paris";
        let QueryMode::Meeting(rows) = parse_query(q) else {
            panic!("{q}")
        };
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[1].short_time(&rows[0]), "21:30 -2d");
        assert_eq!(rows[0].short_time(&rows[0]), "01:30");
        assert_eq!(
            rows[1].time.format("%F %H:%M").to_string(),
            "2026-12-30 21:30"
        );
    }

    #[test]
    fn stepping_a_meeting_crosses_gaps_and_folds_without_moving_fixed_offsets() {
        for (query, minutes, expected) in [
            (
                "time: 2026-03-08 01:45 New York to UTC-05, London",
                15,
                ["03:00 -04:00", "02:00 -05:00", "07:00 +00:00"],
            ),
            (
                "time: 2026-11-01 00:45 New York to UTC-05, London",
                75,
                ["01:00 -05:00", "01:00 -05:00", "06:00 +00:00"],
            ),
            (
                "time: 2026-10-25 00:45 UTC to London, Europe/Paris",
                15,
                ["01:00 +00:00", "01:00 +00:00", "02:00 +01:00"],
            ),
        ] {
            let QueryMode::Meeting(rows) = parse_query(query) else {
                panic!("{query}")
            };
            let next = ClockAnswer::shift_meeting(&rows, minutes).unwrap();
            for (row, time) in next.iter().zip(expected) {
                assert_eq!(format!("{} {}", row.time.format("%H:%M"), row.offset), time);
            }
            assert_eq!(ClockAnswer::shift_meeting(&next, -minutes).unwrap(), rows);
        }
    }

    #[test]
    fn meeting_days_keep_the_source_wall_time_and_recompute_every_zone() {
        for (city, from, days, to, minutes) in [
            ("New York", "2026-03-07", 1, "2026-03-08", 23 * 60),
            ("New York", "2026-10-25", 7, "2026-11-01", 169 * 60),
            (
                "Australia/Lord_Howe",
                "2026-10-03",
                1,
                "2026-10-04",
                23 * 60 + 30,
            ),
            ("UTC-05", "2026-03-07", 1, "2026-03-08", 24 * 60),
            ("Tokyo", "2024-03-01", -1, "2024-02-29", -24 * 60),
        ] {
            let plan = |date: &str| {
                let query = format!("time: {date} 09:00 {city} to London, UTC+05:45, Chicago");
                let QueryMode::Meeting(rows) = parse_query(&query) else {
                    panic!("{query}")
                };
                rows
            };
            let rows = plan(from);
            assert_eq!(rows[0].meeting_day_minutes(days), Some(minutes), "{city}");
            let next = ClockAnswer::shift_meeting(&rows, minutes).unwrap();
            assert_eq!(next, plan(to), "{city}");
            assert_eq!(next[0].meeting_day_minutes(-days), Some(-minutes));
        }
    }

    #[test]
    fn meeting_day_steps_reject_missing_or_ambiguous_targets_not_known_instants() {
        for (start, days) in [
            ("2026-03-07 02:30 New York", 1),
            ("2026-11-08 01:30 New York", -7),
            ("2011-12-29 09:00 Pacific/Apia", 1),
            ("1970-01-01 12:00 UTC", -1),
            ("2099-12-31 12:00 UTC", 1),
            ("2026-03-01 12:00 London", i32::MAX),
            ("2026-03-01 12:00 London", i32::MIN),
        ] {
            let query = format!("time: {start} to UTC, Tokyo");
            let QueryMode::Meeting(rows) = parse_query(&query) else {
                panic!("{query}")
            };
            assert_eq!(rows[0].meeting_day_minutes(days), None, "{query}");
        }
        let QueryMode::Meeting(rows) = parse_query("time: 2026-11-01 00:30 New York to UTC, Tokyo")
        else {
            panic!()
        };
        for (step, hours) in [(60, 25), (120, 24)] {
            let repeated = ClockAnswer::shift_meeting(&rows, step).unwrap();
            assert_eq!(repeated[0].meeting_day_minutes(1), Some(hours * 60));
        }
    }

    #[test]
    fn stepping_a_meeting_is_atomic_at_the_supported_year_limits() {
        for (query, minutes) in [
            ("time: 1970-01-01 05:00 UTC to UTC-05, London", -15),
            ("time: 2099-12-31 15:45 UTC to UTC+08, London", 15),
        ] {
            let QueryMode::Meeting(rows) = parse_query(query) else {
                panic!("{query}")
            };
            assert!(ClockAnswer::shift_meeting(&rows, minutes).is_none());
            assert!(ClockAnswer::shift_meeting(&rows, -minutes).is_some());
        }
    }

    #[test]
    fn invalid_meeting_edits_never_offer_a_partial_copy() {
        for body in [
            "UTC to Tokyo,",
            "Paris, ,UTC",
            ",Beijing",
            "2026-11-01 01:30 New York to Paris,Tokyo",
            "2026-03-08 02:30 New York to Paris,Tokyo",
            "UTC to Tokyo,America/Unknown",
            "2099-12-31 20:00 UTC to London,Beijing",
            "UTC to Tokyo,London,Paris,New York,Beijing,UTC+01",
        ] {
            assert!(
                matches!(
                    parse_for_panel(&format!("time: {body}")),
                    (QueryMode::CalculatorHint(_), None)
                ),
                "{body}"
            );
        }
        assert!(matches!(
            parse_query("apps:time:Tokyo,Paris"),
            QueryMode::Apps(_)
        ));
    }

    #[test]
    fn clock_city_links_resolve_canonically_without_guessing_ambiguous_regions() {
        for (input, expected) in [
            ("Istanbul", "Europe/Istanbul"),
            ("Buenos Aires", "America/Argentina/Buenos_Aires"),
            ("Indianapolis", "America/Indiana/Indianapolis"),
            ("Louisville", "America/Kentucky/Louisville"),
            ("Nicosia", "Asia/Nicosia"),
            ("Mendoza", "America/Argentina/Mendoza"),
        ] {
            let Zone::Named(zone, _) = Zone::parse(&input.to_ascii_lowercase()).unwrap() else {
                panic!("{input}")
            };
            assert_eq!(zone.name(), expected);
            let (short, _) = value(&format!("time: 2026-07-14 09:00 UTC to {input}"));
            let (canonical, _) = value(&format!("time: 2026-07-14 09:00 UTC to {expected}"));
            assert_eq!(short, canonical);
        }
        for query in ["time: Central", "time: West", "time: Pacific"] {
            assert!(matches!(parse_query(query), QueryMode::CalculatorHint(_)));
        }
    }

    #[test]
    fn clock_snapshots_and_relative_days_use_the_source_zone() {
        let now = Utc.with_ymd_and_hms(2024, 12, 31, 16, 30, 0).unwrap();
        for (text, stamp) in [
            ("tokyo", "2025-01-01 01:30"),
            ("now london to hong kong", "2025-01-01 00:30"),
            ("00:30 tokyo to london", "2024-12-31 15:30"),
            ("12:30 am tokyo to london", "2024-12-31 15:30"),
            ("5pm tokyo to london", "2025-01-01 08:00"),
            ("midnight tokyo to london", "2024-12-31 15:00"),
            ("tomorrow noon tokyo to london", "2025-01-02 03:00"),
            ("昨天 下午5点 东京到伦敦", "2024-12-31 08:00"),
            ("明天 00:30 东京到伦敦", "2025-01-01 15:30"),
            ("yesterday 00:30 tokyo to london", "2024-12-30 15:30"),
        ] {
            let (QueryMode::WorldTime(answer), _) = evaluate(text, now, true).unwrap() else {
                panic!("{text}")
            };
            assert_eq!(answer.time.format("%F %H:%M").to_string(), stamp);
        }
    }

    #[test]
    fn week_queries_use_the_starting_city_even_across_a_monday_boundary() {
        // It is Monday in Tokyo and still Sunday in London.
        let now = Utc.with_ymd_and_hms(2024, 12, 29, 16, 30, 0).unwrap();
        for (input, result) in [
            ("this fri noon tokyo to utc", "2025-01-03 03:00"),
            ("this fri noon london to utc", "2024-12-27 12:00"),
            ("next monday 5pm london to utc", "2024-12-30 17:00"),
            ("下周一 下午5点 东京到伦敦", "2025-01-06 08:00"),
        ] {
            let (QueryMode::WorldTime(answer), _) = evaluate(input, now, false).unwrap() else {
                panic!("{input}")
            };
            assert_eq!(
                answer.time.format("%F %H:%M").to_string(),
                result,
                "{input}"
            );
        }
        assert_eq!(
            value("time: 2026-W29-2 5:30pm Beijing to Tokyo"),
            value("time: 2026-07-14 17:30 Beijing to Tokyo")
        );
        assert_eq!(
            parse_for_panel("时间：２０２６－Ｗ２９－２ 下午５：３０ 北京到东京、伦敦"),
            parse_for_panel("time: 2026-07-14 17:30 Beijing to Tokyo, London")
        );
    }

    #[test]
    fn meetings_apply_boundaries_and_offsets_in_the_source_city() {
        let now = Utc.with_ymd_and_hms(2024, 12, 31, 16, 30, 0).unwrap();
        for (query, result) in [
            ("start of year noon tokyo to utc", "2025-01-01 03:00"),
            ("start of year noon london to utc", "2024-01-01 12:00"),
            ("end of next month noon tokyo to utc", "2025-02-28 03:00"),
            ("end of next month noon london to utc", "2025-01-31 12:00"),
            ("上季度末 下午5点 东京到伦敦", "2024-12-31 08:00"),
            (
                "last workday of next month noon tokyo to utc",
                "2025-02-28 03:00",
            ),
            (
                "end of next month 2024-01-31 5pm london to tokyo",
                "2024-03-01 02:00",
            ),
            ("last fri of month noon tokyo to utc", "2025-01-31 03:00"),
            ("last fri of month noon london to utc", "2024-12-27 12:00"),
            (
                "first workday of month noon tokyo to utc",
                "2025-01-01 03:00",
            ),
            (
                "first weekday of month noon london to utc",
                "2024-12-02 12:00",
            ),
            ("本月最后一个工作日 下午5点 东京到伦敦", "2025-01-31 08:00"),
            ("本月第二个星期二 下午5点 东京到伦敦", "2025-01-14 08:00"),
            ("本月末 下午5点 东京到伦敦", "2025-01-31 08:00"),
            (
                "end of month 2024-02-14 +1 business day 5pm london to tokyo",
                "2024-03-02 02:00",
            ),
        ] {
            let (QueryMode::WorldTime(answer), _) = evaluate(query, now, false).unwrap() else {
                panic!("{query}")
            };
            assert_eq!(
                answer.time.format("%F %H:%M").to_string(),
                result,
                "{query}"
            );
        }
        assert_eq!(
            parse_for_panel("时间：２０２４－０２－１４月末 下午５点 北京到东京、伦敦"),
            parse_for_panel("time: 2024-02-29 17:00 Beijing to Tokyo, London")
        );
        assert_eq!(
            parse_for_panel(
                "时间：２０２４－０２－１４本月最后一个周五加１个工作日 下午５点 北京到东京、伦敦"
            ),
            parse_for_panel("time: 2024-02-26 17:00 Beijing to Tokyo, London")
        );
        assert_eq!(
            parse_for_panel("时间：２０２４－０６－１５本月第３个工作日 下午５点 北京到东京、伦敦"),
            parse_for_panel("time: 2024-06-05 17:00 Beijing to Tokyo, London")
        );
        assert_eq!(
            parse_for_panel("时间：２０２４－０１－３１下月底 下午５点 北京到东京、伦敦"),
            parse_for_panel("time: 2024-02-29 17:00 Beijing to Tokyo, London")
        );
        for query in [
            "time: end of next week 2025-03-02 02:30 New York to UTC",
            "time: end of last week 2025-11-05 01:30 New York to UTC, Tokyo",
            "time: start of next year 2099-12-01 noon London to Tokyo",
            "time: end of next 5pm London to Tokyo",
            "time: 21st weekday of month 2024-06-15 5pm London to Tokyo",
            "time: 11st workday of month 2024-06-15 5pm London to Tokyo",
            "时间：２０２４－０２－０１第２２个工作日 下午５点 北京到东京、伦敦",
            "time: 5th fri of month 2024-02-01 5pm London to Tokyo",
            "time: 2nd sun of month 2025-03-01 02:30 New York to UTC",
            "time: 1st sun of month 2025-11-01 01:30 New York to UTC, Tokyo",
            "time: 3th sun of month 2025-03-01 5pm London to Tokyo",
            "time: end of week 2025-03-06 02:30 New York to UTC",
            "time: end of week 2025-10-29 01:30 New York to UTC, Tokyo",
            "time: end of month 2024-02-31 09:00 UTC to Tokyo",
            "time: year end 2024-02-14 UTC to Tokyo",
            "time: end of month UTC to Tokyo",
            "time: end of year 2099-05-01 +1d noon UTC to Tokyo",
        ] {
            assert!(
                matches!(parse_for_panel(query), (QueryMode::CalculatorHint(_), None)),
                "{query}"
            );
        }
    }

    #[test]
    fn explicit_month_meetings_use_the_selected_day_in_the_source_city() {
        assert_eq!(
            value("time: last Friday of 2024-02 5pm London to Tokyo"),
            value("time: 2024-02-23 17:00 London to Tokyo")
        );
        assert_eq!(
            parse_for_panel("时间：２０２４年２月最后一个工作日加１天 下午５点 北京到东京、伦敦"),
            parse_for_panel("time: 2024-03-01 17:00 Beijing to Tokyo, London")
        );
        for text in [
            "2024-02 5pm London",
            "end of 2024-2 noon London",
            "last Fri of 2024-02-29 5pm London",
            "5th Fri of 2024-02 5pm London",
            "end of 2024-02 2024-03-01 5pm London",
            "end of 2024-02 London",
            "2nd Sun of 2025-03 02:30 New York",
            "1st Sun of 2025-11 01:30 New York",
            "end of 1969-12 noon London",
            "start of 2100-01 noon London",
        ] {
            let query = format!("time: {text} to Tokyo");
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
    fn ordinal_meetings_resolve_before_applying_time_zone_rules() {
        assert_eq!(
            value("time: 2024-060 5pm London to Tokyo"),
            value("time: 2024-02-29 17:00 London to Tokyo")
        );
        assert_eq!(
            parse_for_panel("时间：２０２４－３６６加１天 下午５点 北京到东京、伦敦"),
            parse_for_panel("time: 2025-01-01 17:00 Beijing to Tokyo, London")
        );
        for text in [
            "2024-06 5pm London",
            "2024-0600 5pm London",
            "2024-060 London",
            "2024-070 02:30 New York",
            "2024-308 01:30 New York",
            "2099-365 5pm London",
        ] {
            assert!(
                matches!(
                    parse_for_panel(&format!("time: {text} to Tokyo")),
                    (QueryMode::CalculatorHint(_), None)
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn invalid_dates_keep_the_same_hint_when_scheduling_a_meeting() {
        for (text, hint) in [
            ("2024-11-31", "Check the month and day"),
            ("2023-366", "Use 001–365, or 366 in a leap year"),
            ("2021-W53-1", "Check the ISO week and weekday (1–7)"),
        ] {
            let expected = (QueryMode::CalculatorHint(hint), None);
            assert_eq!(parse_for_panel(&format!("date: {text}")), expected);
            for target in ["Tokyo", "Tokyo, Paris"] {
                assert_eq!(
                    parse_for_panel(&format!("time: {text} 5pm London to {target}")),
                    expected
                );
            }
        }
    }

    #[test]
    fn marked_dst_gaps_and_repeated_hours_require_an_explicit_choice() {
        for (text, reason) in [
            (
                "2025-03-09 2:30 am New York to UTC",
                "Skipped hour · choose another time",
            ),
            (
                "2025-11-02 1:30am New York to UTC, Tokyo",
                "Repeated hour · specify UTC offset",
            ),
            (
                "2025-11-02 上午１：３０ 纽约到东京",
                "Repeated hour · specify UTC offset",
            ),
        ] {
            assert_eq!(
                parse_for_panel(&format!("time:{text}")),
                (QueryMode::CalculatorHint(reason), None)
            );
        }
        for (offset, expected) in [("UTC-04", "05:30"), ("UTC-05", "06:30")] {
            let (answer, _) = value(&format!("time: 2025-11-02 1:30 am {offset} to UTC"));
            assert_eq!(answer.time.format("%H:%M").to_string(), expected);
        }
    }

    #[test]
    fn clock_partial_edits_invalid_offsets_and_dst_gaps_or_folds_have_no_target() {
        for input in [
            "",
            "new",
            "cst",
            "gmt+0:6",
            "utc+05:60",
            "utc+14:01",
            "utc-18",
            "utc+１x",
            "00:0 utc to london",
            "12:00:00 utc to tokyo",
            "24:00 utc to tokyo",
            "5 utc to tokyo",
            "5 p utc to tokyo",
            "5:3pm utc to tokyo",
            "5: pm utc to tokyo",
            "5:60 am utc to tokyo",
            "12:00:30 pm utc to tokyo",
            "13pm utc to tokyo",
            "0am utc to tokyo",
            "00:00 am utc to tokyo",
            "12pm am utc to tokyo",
            "5pmutc to tokyo",
            "pm utc to tokyo",
            "midnight pm utc to tokyo",
            "2026-07-14 utc to tokyo",
            "2026-07-14 now utc to tokyo",
            "2026-07-14 5pm to tokyo",
            "2026-07-14 5pm utc to tokyo,",
            "2099-12-31 11pm utc to tokyo",
            "下午 北京到东京",
            "下午５：３ 北京到东京",
            "上午０点 北京到东京",
            "下午１７：３０ 北京到东京",
            "下午5:30pm 北京到东京",
            "上午5:30点 北京到东京",
            "5:30 am UTC+1pm to tokyo",
            "2024-11-31 11:23 utc to tokyo",
            "2021-w53-1 5pm london to tokyo",
            "2025-w10-7 2:30am new york to london",
            "2025-w44-7 1:30am new york to london",
            "this fr noon utc to london",
            "上周一 东京到伦敦",
            "2025-03-09 02:30 new york to london",
            "2025-11-02 01:30 new york to london",
            "1969-06-01 00:00 utc to london",
            "2099-12-31 20:00 utc to beijing",
            "london to",
            "london to paris to nyc",
            "today 9:00 america/unknown to london",
        ] {
            assert!(
                matches!(
                    parse_for_panel(&format!("time: {input}")),
                    (QueryMode::CalculatorHint(_), None)
                ),
                "{input}"
            );
        }
        for q in [
            "time",
            "时间",
            "timezone",
            "Tokyo",
            "runtime: Tokyo",
            "time schedule",
        ] {
            assert!(matches!(parse_query(q), QueryMode::Search(_)));
        }
        assert_eq!(
            parse_query("apps:time:Tokyo"),
            QueryMode::Apps("time:tokyo".into())
        );
        assert_eq!(
            parse_query("/time:Tokyo"),
            QueryMode::Windows("time:tokyo".into())
        );
    }
}
