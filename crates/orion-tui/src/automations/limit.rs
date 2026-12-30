//! ACCOUNTS AT THEIR LIMIT: which Claude accounts have hit a usage limit,
//! and until when — read off a model ask refused with `You've hit your
//! weekly limit · resets Nov 20, 9am`, or a session stopped with a
//! `usage_limit` ([`note`]). Background work steps past an account held
//! here to the next one (`super::account`):
//!
//! - **An ask** moves on inside `oneshot::run_in`; a **session** launches
//!   on, or is carried to, the next account by `super::account`.
//! - **Every account held**: nothing starts (`super::may_start`), no
//!   runner looks for work (`super::tick`), and an ask is refused with
//!   [`all_line`], until the first of them resets ([`next_reset`]).
//! - **It lifts itself.** Past its reset an account is no longer held
//!   ([`held_at`]), and work goes back to it.
//!
//! They live in `<data_dir>/automations/account-limits.json`, so the
//! `orion knowledge backfill` command — another process — and the app see
//! the same ones.

use std::path::PathBuf;

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveTime, TimeZone, Weekday};
use serde::{Deserialize, Serialize};

use crate::oneshot::Account;

/// How long an account is held when its limit says no reset time orion
/// can read: then it is tried again, and held again if the limit is.
pub const UNREAD_RESET: Duration = Duration::hours(1);

/// One account held at its usage limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    /// The account's registry id (`claude`, `claude-2`).
    pub account: String,
    /// What the screens call it: `Work (a@b.co)`.
    pub label: String,
    /// The account's CLI and its environment, as an ask on it runs them
    /// (`oneshot::Account`): what [`Pause::is_on`] knows it by.
    pub program: String,
    pub env: Vec<(String, String)>,
    /// When the limit resets, in ms since the epoch.
    pub until_ms: i64,
    /// Claude's own line about it.
    pub said: String,
}

impl Pause {
    /// The account registered as `account`, asked through `ask`, held for
    /// what was `said` at `at`: the reset read from it
    /// as of then, else [`UNREAD_RESET`] after.
    pub fn of(account: &str, ask: &Account, said: &str, at: DateTime<Local>) -> Self {
        let until_ms = reset_at(said, at).unwrap_or_else(|| (at + UNREAD_RESET).timestamp_millis());
        Pause {
            account: account.to_string(),
            label: ask.label.clone(),
            program: ask.program.clone(),
            env: ask.env.clone(),
            until_ms,
            said: crate::ui::truncate(said.trim(), 200),
        }
    }

    /// Whether an ask through `ask` is one on this account.
    pub fn is_on(&self, ask: &Account) -> bool {
        self.program == ask.program && self.env == ask.env
    }

    /// `3:45pm`, `Tue 9:00am`, `Nov 20 9:00am`: when it resets.
    pub fn until(&self, now: DateTime<Local>) -> String {
        when(self.until_ms, now)
    }

    /// `Work is at its limit until 3:45pm`.
    pub fn line(&self, now: DateTime<Local>) -> String {
        format!("{} is at its limit until {}", self.label, self.until(now))
    }
}

/// Whether `why` — a refused ask's reason, a session's limit line — is a
/// usage limit: Claude's `You've hit your … limit · resets …`, `… limit
/// reached ∙ resets …`, `Claude AI usage limit reached|<epoch>`, running
/// out of extra usage — or orion's own words for one ([`all_line`]).
pub fn is_limit(why: &str) -> bool {
    let why = why.to_ascii_lowercase();
    if why.contains("out of extra usage") {
        return true;
    }
    why.contains("limit")
        && [
            "resets",
            "hit your",
            "limit reached",
            "usage limit",
            "at its limit",
        ]
        .iter()
        .any(|mark| why.contains(mark))
}

/// When the limit `said` resets, in ms since the epoch, as of `now`:
/// `resets 3:45pm` (today, or tomorrow once it has passed), `resets Mon
/// 9am`, `resets Nov 20, 9am (Europe/London)`, `resets in 2h 14m`, or the
/// epoch after a `|`. A time is read in this machine's zone. None when it
/// says nothing readable.
pub fn reset_at(said: &str, now: DateTime<Local>) -> Option<i64> {
    if let Some((_, epoch)) = said.rsplit_once('|') {
        if let Ok(secs) = epoch.trim().parse::<i64>() {
            return Some(secs * 1000);
        }
    }
    let lower = said.to_ascii_lowercase();
    let at = lower.find("resets")? + "resets".len();
    let rest = &lower[at..];
    let rest = rest.split(['(', '\n', '·', '∙', '|']).next()?;
    let rest = rest.trim().trim_start_matches(':').trim();
    let rest = rest
        .strip_prefix("at ")
        .unwrap_or(rest)
        .trim_end_matches('.');
    if let Some(span) = rest.strip_prefix("in ") {
        return span_of(span).map(|d| (now + d).timestamp_millis());
    }
    let words: Vec<&str> = rest
        .split([' ', ','])
        .map(str::trim)
        .filter(|w| !w.is_empty() && !matches!(*w, "at" | "on"))
        .collect();
    let mut time = None;
    let mut month = None;
    let mut day = None;
    let mut weekday = None;
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        // `9 am` as two words is `9am`.
        let joined = words
            .get(i + 1)
            .filter(|next| matches!(**next, "am" | "pm"))
            .map(|next| format!("{word}{next}"));
        if let Some(t) = joined.as_deref().and_then(time_of) {
            time = Some(t);
            i += 2;
            continue;
        }
        if let Some(t) = time_of(word) {
            time = Some(t);
        } else if let Some(m) = month_of(word) {
            month = Some(m);
        } else if let Some(w) = weekday_of(word) {
            weekday = Some(w);
        } else if let Ok(d) = word
            .trim_end_matches(['s', 't', 'n', 'd', 'r', 'h'])
            .parse::<u32>()
        {
            day = Some(d);
        }
        i += 1;
    }
    if time.is_none() && month.is_none() && weekday.is_none() {
        return None;
    }
    let time = time.unwrap_or(NaiveTime::MIN);
    let today = now.date_naive();
    let local = |date: NaiveDate| {
        Local
            .from_local_datetime(&date.and_time(time))
            .earliest()
            .map(|at| at.timestamp_millis())
    };
    let now_ms = now.timestamp_millis();
    let date = match (month, day, weekday) {
        (Some(month), Some(day), _) => {
            let this_year = NaiveDate::from_ymd_opt(today.year(), month, day)?;
            match local(this_year)? < now_ms {
                true => NaiveDate::from_ymd_opt(today.year() + 1, month, day)?,
                false => this_year,
            }
        }
        (_, _, Some(weekday)) => {
            let ahead =
                (7 + weekday.num_days_from_monday() - today.weekday().num_days_from_monday()) % 7;
            let date = today + Duration::days(i64::from(ahead));
            match local(date)? <= now_ms {
                true => date + Duration::days(7),
                false => date,
            }
        }
        _ => match local(today)? <= now_ms {
            true => today.succ_opt()?,
            false => today,
        },
    };
    local(date)
}

/// `3pm`, `3:45pm`, `3:45 pm` (joined), `15:00`.
fn time_of(word: &str) -> Option<NaiveTime> {
    let (clock, half) = match word {
        w if w.ends_with("am") => (&w[..w.len() - 2], Some(false)),
        w if w.ends_with("pm") => (&w[..w.len() - 2], Some(true)),
        w if w.contains(':') => (w, None),
        _ => return None,
    };
    let (h, m) = match clock.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (clock.parse::<u32>().ok()?, 0),
    };
    let h = match half {
        Some(pm) if (1..=12).contains(&h) => h % 12 + if pm { 12 } else { 0 },
        Some(_) => return None,
        None => h,
    };
    NaiveTime::from_hms_opt(h, m, 0)
}

fn month_of(word: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let word = word.trim_end_matches('.');
    (word.len() >= 3)
        .then(|| MONTHS.iter().position(|m| word.starts_with(m)))
        .flatten()
        .map(|at| at as u32 + 1)
}

fn weekday_of(word: &str) -> Option<Weekday> {
    let word = word.trim_end_matches('.');
    (word.len() >= 3).then_some(())?;
    [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
        Weekday::Sat,
        Weekday::Sun,
    ]
    .into_iter()
    .find(|d| word.starts_with(&d.to_string().to_ascii_lowercase()))
}

/// `2h 14m`, `38m`, `3d 9h`, `1 hour 5 minutes`.
fn span_of(span: &str) -> Option<Duration> {
    let mut total = Duration::zero();
    let mut number: Option<i64> = None;
    let mut any = false;
    for word in span.split_whitespace() {
        let digits: String = word.chars().take_while(|c| c.is_ascii_digit()).collect();
        let unit = &word[digits.len()..];
        if !digits.is_empty() {
            number = digits.parse().ok();
        }
        let Some(n) = number.filter(|_| !unit.is_empty()) else {
            continue;
        };
        let part = match unit.chars().next() {
            Some('d') => Duration::days(n),
            Some('h') => Duration::hours(n),
            Some('m') => Duration::minutes(n),
            Some('s') => Duration::seconds(n),
            _ => continue,
        };
        total += part;
        number = None;
        any = true;
    }
    any.then_some(total)
}

/// `when_ms` as a time to read: `3:45pm` today, `Tue 9:00am` this week,
/// `Nov 20 9:00am` past that.
pub fn when(when_ms: i64, now: DateTime<Local>) -> String {
    let Some(at) = Local.timestamp_millis_opt(when_ms).single() else {
        return "later".into();
    };
    let days = (at.date_naive() - now.date_naive()).num_days();
    let clock = at.format("%-I:%M%P").to_string();
    match days {
        0 => clock,
        1..=6 => format!("{} {clock}", at.format("%a")),
        _ => format!("{} {clock}", at.format("%b %-d")),
    }
}

// ---- the accounts held, on disk ----

#[cfg(test)]
thread_local! {
    static TEST_FILE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` with the held accounts kept at `path`. Under test, with none
/// named, nothing is kept: a test never reads or writes the real ones.
#[cfg(test)]
pub fn with_file<T>(path: PathBuf, f: impl FnOnce() -> T) -> T {
    let before = TEST_FILE.with(|p| p.replace(Some(path)));
    let out = f();
    TEST_FILE.with(|p| *p.borrow_mut() = before);
    out
}

fn file() -> Option<PathBuf> {
    #[cfg(test)]
    {
        TEST_FILE.with(|p| p.borrow().clone())
    }
    #[cfg(not(test))]
    {
        Some(super::state_dir().join("account-limits.json"))
    }
}

/// The accounts whose reset is still ahead of `now`.
pub fn held_at(now: DateTime<Local>) -> Vec<Pause> {
    let read = || {
        let text = std::fs::read_to_string(file()?).ok()?;
        serde_json::from_str::<Vec<Pause>>(&text).ok()
    };
    let mut held = read().unwrap_or_default();
    held.retain(|p| p.until_ms > now.timestamp_millis());
    held
}

/// The accounts held now.
pub fn held() -> Vec<Pause> {
    held_at(Local::now())
}

/// The first of `held` to reset.
pub fn next_reset(held: &[Pause]) -> Option<&Pause> {
    held.iter().min_by_key(|p| p.until_ms)
}

/// Why nothing in the background runs with every account in `held`: the
/// first to reset, and when. None with none held.
pub fn all_line(held: &[Pause], now: DateTime<Local>) -> Option<String> {
    let first = next_reset(held)?;
    Some(match held.len() {
        1 => first.line(now),
        _ => format!(
            "Every Claude account is at its limit until {} ({} resets first)",
            first.until(now),
            first.label
        ),
    })
}

/// Hold `pause`'s account, in place of what was known of it.
pub fn note(pause: &Pause) {
    // One write at a time: asks refused together each hold their own.
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(path) = file() else {
        return;
    };
    let mut held = held();
    held.retain(|p| p.account != pause.account);
    held.push(pause.clone());
    if let Err(e) = crate::pr_cache::write_json_atomic(&path, &held) {
        tracing::warn!("background: couldn't keep an account's limit: {e}");
    }
}

/// Whether work that failed with `why` waits for a reset rather than
/// fails: a usage limit, with every account held, so nothing asks again
/// until the first resets.
pub fn waits(why: &str) -> bool {
    is_limit(why) && super::account::all_held(&crate::config::Config::cached(), &held()).is_some()
}

/// An ask through `ask` refused with `why`: when that is a usage limit,
/// its account is held until it resets. The hold, when it is one.
pub fn note_refusal(ask: &Account, why: &str) -> Option<Pause> {
    if !is_limit(why) {
        return None;
    }
    let now = Local::now();
    if let Some(held) = held_at(now).into_iter().find(|p| p.is_on(ask)) {
        return Some(held);
    }
    let cfg = crate::config::Config::load();
    let entry = cfg
        .harness_registry()
        .into_iter()
        .find(|entry| entry.is_claude_account() && Account::of(entry).same_login(ask))?;
    let pause = Pause::of(&entry.id, ask, why, now);
    tracing::warn!("background: {}: {why}", pause.line(now));
    note(&pause);
    Some(pause)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Monday 16 November 2026, 10:00 here.
    fn monday_ten() -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 11, 16, 10, 0, 0)
            .single()
            .unwrap()
    }

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        Local
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .unwrap()
            .timestamp_millis()
    }

    #[test]
    fn a_limit_is_told_from_any_other_failure() {
        for said in [
            "You've hit your weekly limit · resets Nov 20, 9am (Europe/London)",
            "You've hit your limit · resets 3pm",
            "5-hour limit reached ∙ resets 3pm",
            "Claude AI usage limit reached|1763650800",
            "You're out of extra usage · resets 4pm",
            "Work (a@b.co) is at its limit until 3:00pm",
            "Every Claude account is at its limit until 3:00pm (Work resets first)",
        ] {
            assert!(is_limit(said), "{said}");
        }
        for said in [
            "Not logged in · Please run /login",
            "claude timed out after 600s",
            "the model's JSON did not read: expected value",
            "a rule about rate limits in the codebase",
        ] {
            assert!(!is_limit(said), "{said}");
        }
    }

    #[test]
    fn the_reset_time_is_read_in_every_shape_claude_says_it() {
        let now = monday_ten();
        let reset = |said: &str| reset_at(said, now);
        assert_eq!(
            reset("You've hit your session limit · resets 3:45pm"),
            Some(at(2026, 11, 16, 15, 45))
        );
        assert_eq!(
            reset("You've hit your limit · resets 9am"),
            Some(at(2026, 11, 17, 9, 0)),
            "a time already past today is tomorrow's"
        );
        assert_eq!(
            reset("You've hit your weekly limit · resets Nov 20, 9am (Europe/London)"),
            Some(at(2026, 11, 20, 9, 0))
        );
        assert_eq!(
            reset("weekly limit reached ∙ resets Nov 20 at 9:30 am"),
            Some(at(2026, 11, 20, 9, 30))
        );
        assert_eq!(
            reset("You've hit your limit · resets Jan 2, 5pm"),
            Some(at(2027, 1, 2, 17, 0)),
            "a date already past this year is next year's"
        );
        assert_eq!(
            reset("Weekly limit reached ∙ resets Thu 9am"),
            Some(at(2026, 11, 19, 9, 0))
        );
        assert_eq!(
            reset("Weekly limit reached ∙ resets Monday at 8am"),
            Some(at(2026, 11, 23, 8, 0)),
            "today's weekday already past is next week's"
        );
        assert_eq!(
            reset("limit reached · resets 18:30"),
            Some(at(2026, 11, 16, 18, 30))
        );
        assert_eq!(
            reset("limit reached · resets in 2h 14m"),
            Some(at(2026, 11, 16, 12, 14))
        );
        assert_eq!(
            reset("Claude AI usage limit reached|1763650800"),
            Some(1_763_650_800_000)
        );
        assert_eq!(reset("You've hit your limit"), None);
        assert_eq!(reset("resets soon"), None);
    }

    #[test]
    fn a_reset_reads_as_a_time_of_day_a_weekday_or_a_date() {
        let now = monday_ten();
        assert_eq!(when(at(2026, 11, 16, 15, 45), now), "3:45pm");
        assert_eq!(when(at(2026, 11, 19, 9, 0), now), "Thu 9:00am");
        assert_eq!(when(at(2026, 12, 1, 9, 0), now), "Dec 1 9:00am");
    }

    fn account(label: &str, dir: &str) -> Account {
        Account {
            program: "claude".into(),
            env: vec![("CLAUDE_CONFIG_DIR".into(), dir.into())],
            label: label.into(),
        }
    }

    /// A limit's line holds its own account until the reset it names, and
    /// no longer; each account is held on its own, the first to reset
    /// named when all are.
    #[test]
    fn each_account_is_held_until_its_own_reset() {
        let dir = tempfile::tempdir().unwrap();
        with_file(dir.path().join("limits.json"), || {
            // Read back against the real clock by `note`: next year's.
            let now = Local::now();
            let hours = |n| now + Duration::hours(n);
            let held_for = |id: &str, label: &str, n: i64| Pause {
                until_ms: hours(n).timestamp_millis(),
                ..Pause::of(id, &account(label, id), "You've hit your limit", now)
            };
            let (work, own) = (held_for("w", "Work", 5), held_for("p", "Personal", 2));
            note(&work);
            assert_eq!(held_at(now), std::slice::from_ref(&work));
            assert!(work.is_on(&account("Work", "w")));
            assert!(!work.is_on(&account("Personal", "p")));
            let line = all_line(&held_at(now), now).unwrap();
            assert_eq!(line, work.line(now));
            assert!(is_limit(&line), "its words read as a limit too: {line}");

            note(&own);
            // Noted again, it is held once.
            note(&own);
            let held = held_at(now);
            assert_eq!(held.len(), 2);
            assert_eq!(next_reset(&held), Some(&own));
            let line = all_line(&held, now).unwrap();
            assert!(line.ends_with("(Personal resets first)"), "{line}");
            assert!(is_limit(&line), "{line}");

            assert_eq!(held_at(hours(3)), [work], "Personal has reset");
            assert!(held_at(hours(6)).is_empty());
        });
        assert_eq!(all_line(&[], monday_ten()), None);
    }

    #[test]
    fn a_limit_with_no_reset_waits_an_hour() {
        let now = monday_ten();
        let pause = Pause::of(
            "claude",
            &account("Work", "/w"),
            "You've hit your limit",
            now,
        );
        assert_eq!(pause.until_ms, (now + UNREAD_RESET).timestamp_millis());
    }

    #[test]
    fn with_no_file_named_a_test_keeps_no_limit() {
        let now = monday_ten();
        note(&Pause::of(
            "claude",
            &account("Work", "/w"),
            "resets 3pm",
            now,
        ));
        assert!(held_at(now).is_empty());
    }
}
