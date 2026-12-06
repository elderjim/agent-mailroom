//! Text formatting shared by `layout`, which measures it, `view` and `header`,
//! which draw it, and `app`, which groups messages by day. Times are shown in
//! the local zone; the store holds them as RFC 3339 text. Functions that
//! compare against the present take the wall clock from `tui::Now`, never
//! from the system, so tests pass fixed times.

use std::collections::HashMap;

use chrono::{DateTime, Local, NaiveDate, Utc};
use ratatui::text::{Line, Span};

use crate::store::{Agent, MessageSummary};

/// How recently an agent was seen, as the sidebar and header show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// Seen within `ACTIVE_SECONDS`.
    Active,
    /// Seen within `IDLE_SECONDS`.
    Idle,
    /// Seen longer ago, or the time does not parse.
    Away,
}

/// An agent seen this many seconds ago or less counts as active (2 minutes).
const ACTIVE_SECONDS: i64 = 2 * 60;

/// An agent seen this many seconds ago or less counts as idle (30 minutes).
const IDLE_SECONDS: i64 = 30 * 60;

/// The presence of an agent last seen at `last_seen`, an RFC 3339 time, as of
/// `now`.
pub fn presence(last_seen: &str, now: DateTime<Utc>) -> Presence {
    match seconds_since(last_seen, now) {
        Some(s) if s <= ACTIVE_SECONDS => Presence::Active,
        Some(s) if s <= IDLE_SECONDS => Presence::Idle,
        _ => Presence::Away,
    }
}

/// Seconds from the RFC 3339 time `raw` to `now`, or `None` when it does not
/// parse. A time in the future counts as 0.
fn seconds_since(raw: &str, now: DateTime<Utc>) -> Option<i64> {
    let then = DateTime::parse_from_rfc3339(raw).ok()?;
    Some((now - then.with_timezone(&Utc)).num_seconds().max(0))
}

/// How long ago the RFC 3339 time `raw` was, as of `now`. Short form for the
/// sidebar (`now`, `5m`, `3h`, `2d`), long form for the reader (`just now`,
/// `5 min ago`, `3 h ago`, `2 d ago`). A time that does not parse gives an
/// empty string.
pub fn ago(raw: &str, now: DateTime<Utc>, long: bool) -> String {
    let Some(s) = seconds_since(raw, now) else {
        return String::new();
    };
    let (n, short_unit, long_unit) = match s {
        0..60 => return if long { "just now" } else { "now" }.to_string(),
        60..3600 => (s / 60, "m", "min"),
        3600..86_400 => (s / 3600, "h", "h"),
        _ => (s / 86_400, "d", "d"),
    };
    if long {
        format!("{n} {long_unit} ago")
    } else {
        format!("{n}{short_unit}")
    }
}

/// The local calendar date of the RFC 3339 time `raw`, or `None` when it does
/// not parse.
pub fn local_date(raw: &str) -> Option<NaiveDate> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|t| t.with_timezone(&Local).date_naive())
}

/// Today's local date as of `now`.
pub fn today(now: DateTime<Utc>) -> NaiveDate {
    now.with_timezone(&Local).date_naive()
}

/// The label of the day rule above `date`'s messages: `Today`, `Yesterday`,
/// or the weekday, day and month (`Mon 19 Oct`), with the year added when it
/// is not the current one.
pub fn day_label(date: NaiveDate, today: NaiveDate) -> String {
    if date == today {
        "Today".to_string()
    } else if today.pred_opt() == Some(date) {
        "Yesterday".to_string()
    } else if date.format("%Y").to_string() == today.format("%Y").to_string() {
        date.format("%a %d %b").to_string()
    } else {
        date.format("%a %d %b %Y").to_string()
    }
}

/// The time of the RFC 3339 `raw` as the reader's `sent` line shows it:
/// `HH:MM` when it falls on `today`, otherwise the date too.
pub fn sent_time(raw: &str, today: NaiveDate) -> String {
    if local_date(raw) == Some(today) {
        local_time(raw, "%H:%M")
    } else {
        local_time(raw, "%a %d %b %H:%M")
    }
}

/// `subject` with any leading `Re:` prefixes removed, in any letter case. The
/// message list marks replies with `↳`, so the prefix adds nothing there.
pub fn strip_re(subject: &str) -> &str {
    let mut rest = subject.trim_start();
    while rest.len() >= 3 && rest.is_char_boundary(3) && rest[..3].eq_ignore_ascii_case("re:") {
        rest = rest[3..].trim_start();
    }
    rest
}

/// Short names for the agents of one channel. An agent shows as its role, or
/// as `role·prefix` when another agent in the channel has the same role.
/// `human`, `all` and names not in the channel show as written, except that
/// an unknown `prefix--role` name shows as its role.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisplayNames {
    /// Short name by full name, for the channel's agents.
    names: HashMap<String, String>,
}

impl DisplayNames {
    /// The short names for `agents`.
    pub fn new(agents: &[Agent]) -> DisplayNames {
        let mut by_role: HashMap<&str, usize> = HashMap::new();
        for agent in agents {
            *by_role.entry(agent.role.as_str()).or_default() += 1;
        }
        let names = agents
            .iter()
            .map(|agent| {
                let short = if by_role.get(agent.role.as_str()).copied().unwrap_or(0) > 1 {
                    format!("{}·{}", agent.role, prefix(&agent.name))
                } else {
                    agent.role.clone()
                };
                (agent.name.clone(), short)
            })
            .collect();
        DisplayNames { names }
    }

    /// The short name for `name`.
    pub fn get(&self, name: &str) -> String {
        if let Some(short) = self.names.get(name) {
            return short.clone();
        }
        match name.split_once("--") {
            Some((_, role)) => role.to_string(),
            None => name.to_string(),
        }
    }
}

/// The generated prefix of a `prefix--role` agent name, or the whole name
/// when it has no `--`.
pub fn prefix(name: &str) -> &str {
    name.split_once("--").map_or(name, |(p, _)| p)
}

/// The `to` of `summary` as short names joined by `, `. `all` and `human`
/// stay as they are.
pub fn recipients(summary: &MessageSummary, names: &DisplayNames) -> String {
    summary
        .to
        .iter()
        .map(|n| names.get(n))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The rows of the reader's header card for `summary`: `from`, `to`, `sent`,
/// and `flags` when the message is urgent or expects no reply. `layout` uses
/// this to size the reader head and `view` draws that many rows.
pub fn card_rows(summary: &MessageSummary) -> u16 {
    if has_flags(summary) { 4 } else { 3 }
}

/// Whether `summary` differs from the defaults the `flags` card row reports:
/// urgent importance or no reply expected.
pub fn has_flags(summary: &MessageSummary) -> bool {
    summary.importance == crate::store::Importance::Urgent || !summary.reply_expected
}

/// Formats an RFC 3339 timestamp in the local time zone with the `chrono`
/// format string `format`, or returns it as is when it does not parse. A bad
/// timestamp then shows as stored instead of hiding the message row.
pub fn local_time(raw: &str, format: &str) -> String {
    DateTime::parse_from_rfc3339(raw)
        .map(|t| t.with_timezone(&Local).format(format).to_string())
        .unwrap_or_else(|_| raw.to_string())
}

/// `text` if it is at most `width` columns wide, otherwise its longest prefix
/// that fits in `width - 1` columns followed by `…`. Widths are display
/// columns, as ratatui measures them. A width of 0 gives an empty string.
pub fn fit(text: &str, width: usize) -> String {
    if Line::raw(text).width() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut cut = String::new();
    let mut used = 0;
    for c in text.chars() {
        let mut buf = [0; 4];
        let w = Span::raw(&*c.encode_utf8(&mut buf)).width();
        if used + w + 1 > width {
            break;
        }
        used += w;
        cut.push(c);
    }
    cut.push('…');
    cut
}

/// The display width of `text` in columns, as ratatui measures it.
pub fn width(text: &str) -> usize {
    Span::raw(text).width()
}

/// Tests for time formatting, names and subjects.
#[cfg(test)]
mod tests {
    use chrono::{DateTime, NaiveDate, Utc};

    use super::{DisplayNames, Presence, ago, day_label, fit, local_time, presence, strip_re};
    use crate::store::Agent;

    /// The expected text for the tests: `raw` converted to the local zone and
    /// formatted, written out without `local_time`. Panics on an unparsable `raw`.
    fn local(raw: &str, format: &str) -> String {
        chrono::DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format(format)
            .to_string()
    }

    /// `2026-10-21T12:00:00Z`, the fixed present for the tests.
    fn noon() -> DateTime<Utc> {
        "2026-10-21T12:00:00Z".parse().unwrap()
    }

    /// An agent named `name` with role `role` and nothing else set.
    fn agent(name: &str, role: &str) -> Agent {
        Agent {
            name: name.into(),
            role: role.into(),
            task: None,
            program: None,
            model: None,
            registered_at: String::new(),
            last_seen_at: String::new(),
        }
    }

    /// Case: text that is not RFC 3339 comes back unchanged. Fixture: the string
    /// `not a time`.
    #[test]
    fn local_time_falls_back_to_the_raw_text_when_it_does_not_parse() {
        assert_eq!(local_time("not a time", "%H:%M"), "not a time");
    }

    /// Case: an RFC 3339 timestamp is converted to local time and formatted with
    /// the given pattern. Fixture: a UTC timestamp with milliseconds and a
    /// date-and-time pattern, which gives 16 characters in any zone.
    #[test]
    fn local_time_formats_an_rfc3339_timestamp_in_the_requested_shape() {
        let text = local_time("2026-10-21T13:45:12.000Z", "%Y-%m-%d %H:%M");
        assert_eq!(text, local("2026-10-21T13:45:12.000Z", "%Y-%m-%d %H:%M"));
        assert_eq!(text.len(), 16, "{text}");
    }

    /// Case: an agent shows as its role, two agents sharing a role show as
    /// `role·prefix`, an unknown agent name shows as its role, and `all` and
    /// `human` stay as they are. Fixture: three agents, two of them `backend`.
    #[test]
    fn display_names_should_show_role_and_add_prefix_when_roles_clash() {
        let names = DisplayNames::new(&[
            agent("deft-jasper--coordinator", "coordinator"),
            agent("calm-otter--backend", "backend"),
            agent("warm-plover--backend", "backend"),
        ]);
        assert_eq!(names.get("deft-jasper--coordinator"), "coordinator");
        assert_eq!(names.get("calm-otter--backend"), "backend·calm-otter");
        assert_eq!(names.get("odd-newt--docs"), "docs");
        assert_eq!(names.get("all"), "all");
        assert_eq!(names.get("human"), "human");
    }

    /// Case: `ago` rounds down to `now`, minutes, hours and days in both
    /// forms. Fixture: times 30 seconds, 2 minutes, 3 hours and 2 days before
    /// `noon`.
    #[test]
    fn ago_should_round_to_now_minutes_hours_and_days() {
        let cases = [
            ("2026-10-21T11:59:30Z", "now", "just now"),
            ("2026-10-21T11:58:00Z", "2m", "2 min ago"),
            ("2026-10-21T09:00:00Z", "3h", "3 h ago"),
            ("2026-10-19T12:00:00Z", "2d", "2 d ago"),
        ];
        for (raw, short, long) in cases {
            assert_eq!(ago(raw, noon(), false), short, "{raw}");
            assert_eq!(ago(raw, noon(), true), long, "{raw}");
        }
    }

    /// Case: the day rule says `Today`, `Yesterday`, the weekday and date in
    /// the current year, and adds the year otherwise. Fixture: dates around
    /// 2026-10-21.
    #[test]
    fn day_label_should_say_today_yesterday_or_the_date() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 21).unwrap();
        let day = |m, d| NaiveDate::from_ymd_opt(2026, m, d).unwrap();
        assert_eq!(day_label(today, today), "Today");
        assert_eq!(day_label(day(10, 20), today), "Yesterday");
        assert_eq!(day_label(day(10, 19), today), "Mon 19 Oct");
        let last_year = NaiveDate::from_ymd_opt(2025, 10, 19).unwrap();
        assert_eq!(day_label(last_year, today), "Sun 19 Oct 2025");
    }

    /// Case: leading `Re:` prefixes go in any case and number, and a subject
    /// without one is unchanged. Fixture: four subjects.
    #[test]
    fn strip_re_should_remove_leading_re_in_any_case() {
        assert_eq!(strip_re("Re: plan"), "plan");
        assert_eq!(strip_re("re: RE:plan"), "plan");
        assert_eq!(strip_re("Reply"), "Reply");
        assert_eq!(strip_re("Ré"), "Ré");
    }

    /// Case: presence is active up to 2 minutes, idle up to 30 and away after,
    /// and away for a time that does not parse. Fixture: times before `noon`.
    #[test]
    fn presence_should_follow_the_two_and_thirty_minute_rules() {
        assert_eq!(presence("2026-10-21T11:58:00Z", noon()), Presence::Active);
        assert_eq!(presence("2026-10-21T11:57:59Z", noon()), Presence::Idle);
        assert_eq!(presence("2026-10-21T11:30:00Z", noon()), Presence::Idle);
        assert_eq!(presence("2026-10-21T11:29:59Z", noon()), Presence::Away);
        assert_eq!(presence("garbage", noon()), Presence::Away);
    }

    /// Case: `fit` keeps text that fits and cuts longer text to the width
    /// with `…`. Fixture: `abcdef` at widths 6, 4 and 0.
    #[test]
    fn fit_should_cut_with_an_ellipsis() {
        assert_eq!(fit("abcdef", 6), "abcdef");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("abcdef", 0), "");
    }
}
