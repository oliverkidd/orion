//! The CALENDAR, the board's right column under Slack: the meetings that
//! wait on you pinned under its heading — takeaways to place, or a read
//! that failed (`automations::meeting_takeaways`) — then this week's
//! meetings one day at a time, each marked with whether it is read for
//! takeaways and what came of it. Meetings make no cards: everything a
//! meeting asks of you is here.

use crate::app::App;
use crate::automations::meeting_takeaways::{Meeting, Stage};

/// How a calendar row's mark or status is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Read, its takeaways waiting: green.
    Read,
    /// Picked: read when it ends, or being read.
    Picked,
    /// A read that failed or found no transcript.
    Failed,
    /// Not picked, or done with.
    Quiet,
    /// Not a Teams meeting: nothing to pick.
    Off,
}

/// Enter's word on a meeting whose takeaways wait.
pub const PLACE: &str = "place takeaways";
/// Enter's word on a meeting whose read failed.
pub const RETRY: &str = "retry";

/// What the keys do on one row: None (or false) is a key that does
/// nothing there, drawn faint in the CALENDAR's keys lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RowKeys {
    /// Enter: [`PLACE`] or [`RETRY`].
    pub enter: Option<&'static str>,
    /// `x`: no longer pinned.
    pub dismiss: bool,
    /// `space`: read this one, or not.
    pub space: Option<&'static str>,
    /// `a`: read every sitting of its series, or not.
    pub series: Option<&'static str>,
}

/// One meeting on the CALENDAR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalRow {
    /// The calendar event's id, which its kept meeting shares.
    pub id: String,
    /// When it starts, local: `09:45`; on a pinned row its day too,
    /// `Mon 09:45`.
    pub time: String,
    pub subject: String,
    /// Whether it is read: `●` yes, `○` no, `·` no Teams link — on a
    /// pinned row `✗` failed or `✓` takeaways to place.
    pub mark: &'static str,
    pub mark_tone: Tone,
    /// A sitting of a series you always read: `↻`.
    pub always: bool,
    /// What became of it, short: `2 to place`, `at end`.
    pub status: String,
    pub tone: Tone,
    /// Pinned under the heading, above the days.
    pub pinned: bool,
    pub keys: RowKeys,
}

/// One tab of the CALENDAR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalDay {
    /// `Mon` … `Sun`.
    pub label: String,
    pub today: bool,
    pub rows: Vec<CalRow>,
}

/// The CALENDAR: what waits on you, then the week.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Calendar {
    pub pinned: Vec<CalRow>,
    pub days: Vec<CalDay>,
}

/// The CALENDAR now: the kept meetings that wait on you and aren't
/// dismissed, oldest first, from any day; then this week Monday to
/// Sunday, each with its meetings in start order.
pub fn calendar(app: &App) -> Calendar {
    use crate::automations::meeting_takeaways::{chosen, readable};
    use chrono::Local;
    let now = chrono::Utc::now();
    let local = now.with_timezone(&Local);
    let (from, _) = crate::microsoft::calendar::week_of(&local);
    let monday = from.with_timezone(&Local).date_naive();
    let shared = &app.automations.meetings;
    let every = app.microsoft.settings.takeaways_every_meeting;
    let mut waiting: Vec<&Meeting> = shared.kept.meetings.iter().filter(|m| m.pinned()).collect();
    waiting.sort_by_key(|m| m.start);
    let pinned = waiting
        .into_iter()
        .map(|m| {
            let (tone, status) = kept_look(m);
            let (mark, mark_tone) = match m.failed() {
                true => ("✗", Tone::Failed),
                false => ("✓", Tone::Read),
            };
            CalRow {
                id: m.id.clone(),
                time: m.start.with_timezone(&Local).format("%a %H:%M").to_string(),
                subject: m.subject.clone(),
                mark,
                mark_tone,
                always: false,
                status,
                tone,
                pinned: true,
                keys: RowKeys {
                    dismiss: true,
                    ..kept_keys(m)
                },
            }
        })
        .collect();
    let mut days = Vec::new();
    for n in 0..7 {
        let date = monday + chrono::Days::new(n);
        let rows = app
            .microsoft
            .events
            .iter()
            .filter(|e| e.start.with_timezone(&Local).date_naive() == date)
            .map(|event| {
                let kept = shared.meeting(&event.id);
                let can = readable(event);
                let picked = can && chosen(&shared.kept, every, event);
                let always = can
                    && event
                        .series
                        .as_ref()
                        .is_some_and(|s| shared.kept.series.contains(s));
                let on_now = event.running(now);
                let (mark, mark_tone) = match (can, picked) {
                    (false, _) => ("·", Tone::Off),
                    (true, true) => ("●", Tone::Picked),
                    (true, false) => ("○", Tone::Quiet),
                };
                let (tone, status) = match kept {
                    _ if !can => (Tone::Off, "no Teams link".to_string()),
                    Some(m) => kept_look(m),
                    None if picked && on_now => (Tone::Picked, "on now · at end".into()),
                    None if picked => (Tone::Picked, "at end".into()),
                    None if on_now => (Tone::Picked, "on now".into()),
                    None => (Tone::Quiet, String::new()),
                };
                let mut keys = kept.map(kept_keys).unwrap_or_default();
                keys.dismiss = kept.is_some_and(Meeting::pinned);
                if can {
                    keys.space = Some(match (always, picked) {
                        (true, true) => "skip this one",
                        (_, true) => "don't transcribe",
                        (_, false) => "transcribe this one",
                    });
                    if event.series.is_some() {
                        keys.series = Some(match always {
                            true => "stop the series",
                            false => "transcribe the series",
                        });
                    }
                }
                CalRow {
                    id: event.id.clone(),
                    time: event
                        .start
                        .with_timezone(&Local)
                        .format("%H:%M")
                        .to_string(),
                    subject: event.subject.clone(),
                    mark,
                    mark_tone,
                    always,
                    status,
                    tone,
                    pinned: false,
                    keys,
                }
            })
            .collect();
        days.push(CalDay {
            label: date.format("%a").to_string(),
            today: date == local.date_naive(),
            rows,
        });
    }
    Calendar { pinned, days }
}

/// A kept meeting's status and its colour.
fn kept_look(m: &Meeting) -> (Tone, String) {
    let tone = match &m.stage {
        Stage::Waiting | Stage::Reading => return (Tone::Picked, "reading…".into()),
        Stage::ToPlace => Tone::Read,
        Stage::Added(_) | Stage::NothingForYou => Tone::Quiet,
        Stage::NoTranscript | Stage::Failed(_) => Tone::Failed,
    };
    (tone, m.state().0)
}

/// What Enter does on a kept meeting, when it does anything.
fn kept_keys(m: &Meeting) -> RowKeys {
    let enter = match &m.stage {
        Stage::ToPlace => Some(PLACE),
        _ if m.failed() => Some(RETRY),
        _ => None,
    };
    RowKeys {
        enter,
        ..RowKeys::default()
    }
}

/// Enter on a calendar row: its takeaways placed, or a failed read tried
/// again; nothing on a row with neither (`space` picks).
pub fn enter(app: &mut App, row: &CalRow) {
    use crate::automations::meeting_takeaways as mt;
    match row.keys.enter {
        Some(PLACE) => {
            app.overlay = None;
            mt::open(app, &row.id, false);
        }
        Some(_) => mt::retry(app, &row.id),
        None => {}
    }
}
