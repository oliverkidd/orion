//! The MEETINGS section: a meeting whose takeaways wait for you to place
//! them (`automations::meeting_takeaways`), or whose transcript couldn't
//! be read. Enter opens its TAKEAWAYS SCREEN, or reads it again.

use super::model::{Card, CardSource, CardTarget, Section};
use crate::app::App;
use crate::automations::meeting_takeaways::{Meeting, Stage};

/// Meeting takeaways' meetings, as cards.
pub struct Meetings;

impl CardSource for Meetings {
    fn cards(&self, app: &App) -> Vec<Card> {
        app.automations
            .meetings
            .kept
            .meetings
            .iter()
            .filter_map(card)
            .collect()
    }
}

/// `meeting`'s card, while it waits on you.
pub fn card(meeting: &Meeting) -> Option<Card> {
    let (sub, urgency) = match &meeting.stage {
        Stage::ToPlace => match meeting.accepted() {
            1 => ("1 takeaway for you to place".to_string(), 0),
            n => (format!("{n} takeaways for you to place"), 0),
        },
        Stage::Failed(why) => (format!("couldn't read the takeaways · {why}"), 1),
        _ => return None,
    };
    Some(Card::new(
        Section::Meetings,
        CardTarget::Meeting {
            id: meeting.id.clone(),
        },
        meeting.subject.clone(),
        sub,
        meeting.end,
        urgency,
    ))
}

// ---- the CALENDAR ----

/// How a calendar row's mark is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Read: its takeaways are in.
    Read,
    /// Picked: read when it ends, or being read.
    Picked,
    /// Picked, and nothing came of it.
    Failed,
    /// Not picked, or read with nothing for you.
    Quiet,
    /// Not a Teams meeting: nothing to pick.
    Off,
}

/// One meeting on the board's CALENDAR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalRow {
    /// The calendar event's id, which its kept meeting shares.
    pub id: String,
    /// When it starts, local: `09:45` — on an `Earlier` row, its day: `Fri`.
    pub time: String,
    pub subject: String,
    /// A sitting of a series you always read: `↻`.
    pub always: bool,
    pub glyph: &'static str,
    pub tone: Tone,
    /// What became of it, short: `3 to place`, `reads at end`.
    pub status: String,
    /// The keys it answers and what each does, for the line under it.
    pub keys: Vec<(&'static str, String)>,
    /// One kept from before this week: only Enter acts on it.
    pub earlier: bool,
}

/// One tab of the CALENDAR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalDay {
    /// `Mon` … `Sun`, or `Earlier`.
    pub label: String,
    pub today: bool,
    pub rows: Vec<CalRow>,
}

/// The CALENDAR's tabs: `Earlier` while a meeting from before this week
/// still has takeaways to place or couldn't be read, then this week
/// Monday to Sunday, each with its meetings in start order.
pub fn calendar(app: &App) -> Vec<CalDay> {
    use crate::automations::meeting_takeaways::{chosen, readable};
    use chrono::Local;
    let now = chrono::Utc::now();
    let local = now.with_timezone(&Local);
    let (from, _) = crate::microsoft::calendar::week_of(&local);
    let monday = from.with_timezone(&Local).date_naive();
    let shared = &app.automations.meetings;
    let every = app.microsoft.settings.takeaways_every_meeting;
    let mut days = Vec::new();
    let earlier: Vec<CalRow> = shared
        .kept
        .meetings
        .iter()
        .filter(|m| m.start < from && m.waits_on_you())
        .map(|m| {
            let (glyph, tone, status) = kept_look(m);
            CalRow {
                id: m.id.clone(),
                time: m.start.with_timezone(&Local).format("%a").to_string(),
                subject: m.subject.clone(),
                always: false,
                glyph,
                tone,
                status,
                keys: kept_keys(m),
                earlier: true,
            }
        })
        .collect();
    if !earlier.is_empty() {
        days.push(CalDay {
            label: "Earlier".into(),
            today: false,
            rows: earlier,
        });
    }
    for n in 0..7 {
        let date = monday + chrono::Days::new(n);
        let rows = app
            .microsoft
            .events
            .iter()
            .filter(|e| e.start.with_timezone(&Local).date_naive() == date)
            .map(|event| {
                let kept = shared.meeting(&event.id);
                let picked = chosen(&shared.kept, every, event);
                let always = event
                    .series
                    .as_ref()
                    .is_some_and(|s| shared.kept.series.contains(s));
                let (glyph, tone, status) = match kept {
                    _ if !readable(event) => ("·", Tone::Off, "no Teams link".to_string()),
                    Some(m) => kept_look(m),
                    None if picked && event.running(now) => ("◉", Tone::Picked, "on now".into()),
                    None if picked => ("◉", Tone::Picked, "reads at end".into()),
                    None if event.running(now) => ("○", Tone::Quiet, "on now".into()),
                    None => ("○", Tone::Quiet, String::new()),
                };
                let mut keys = Vec::new();
                if readable(event) {
                    let pick = match (picked, always) {
                        (true, true) => "skip this one",
                        (true, false) => "don't read it",
                        (false, _) if event.end <= now => "read it now",
                        (false, _) => "read when it ends",
                    };
                    keys.push(("space", pick.to_string()));
                    if event.series.is_some() {
                        let series = match always {
                            true => "stop always reading",
                            false => "always read this series",
                        };
                        keys.push(("a", series.to_string()));
                    }
                }
                if let Some(m) = kept {
                    keys.extend(kept_keys(m));
                }
                CalRow {
                    id: event.id.clone(),
                    time: event
                        .start
                        .with_timezone(&Local)
                        .format("%H:%M")
                        .to_string(),
                    subject: event.subject.clone(),
                    always,
                    glyph,
                    tone,
                    status,
                    keys,
                    earlier: false,
                }
            })
            .collect();
        days.push(CalDay {
            label: date.format("%a").to_string(),
            today: date == local.date_naive(),
            rows,
        });
    }
    days
}

/// A kept meeting's mark and status, in the panel's words.
fn kept_look(m: &Meeting) -> (&'static str, Tone, String) {
    let (glyph, tone) = match &m.stage {
        Stage::Waiting | Stage::Reading => return ("◉", Tone::Picked, "reading…".into()),
        Stage::ToPlace | Stage::Added(_) => ("✓", Tone::Read),
        Stage::NothingForYou => ("✓", Tone::Quiet),
        Stage::NoTranscript | Stage::Failed(_) => ("✗", Tone::Failed),
    };
    (glyph, tone, m.state().0)
}

/// What Enter does on a kept meeting, when it does anything.
fn kept_keys(m: &Meeting) -> Vec<(&'static str, String)> {
    match &m.stage {
        Stage::ToPlace => vec![("enter", "place its takeaways".to_string())],
        Stage::Failed(_) => vec![("enter", "read it again".to_string())],
        _ => Vec::new(),
    }
}

/// Enter on a calendar row: a kept meeting's takeaways (or a read again
/// of one that failed); else, like `space`, picked or not.
pub fn enter(app: &mut App, row: &CalRow) {
    use crate::automations::meeting_takeaways as mt;
    let acts = app
        .automations
        .meetings
        .meeting(&row.id)
        .is_some_and(Meeting::waits_on_you);
    if acts {
        app.overlay = None;
        mt::open(app, &row.id, false);
    } else if !row.earlier {
        mt::toggle_pick(app, &row.id);
    }
}
