//! The NEEDS YOU BOARD: what `⌘K` shows before anything is typed — the
//! cards of every source in three columns, a cursor that walks them, and
//! a section folded to `+N more  →` where its cards don't fit.
//!
//! The board keeps a snapshot of the cards ([`Board::set_cards`]), taken
//! as it opens and again as anything under it changes, so the keys and
//! the draw read the same list. Laying a column out is [`Board::slots`]'
//! and [`Board::column_layout`]'s; drawing it is [`draw`]'s.
//!
//! The right column's lower section is the CALENDAR, not cards: this
//! week's meetings one day at a time (`Tab` / `⇧Tab`, or a click on a day),
//! one line each, the selected one with its keys under it — `space` picks
//! it for meeting takeaways, `a` always reads its series, Enter places
//! its takeaways ([`super::meetings::calendar`]).

use chrono::Utc;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::model::{Card, CardKey, Column, Section};
use crate::hints::Hint;
use crate::text_input::TextInput;
use crate::theme::Theme;

/// The board's own keys, as its key arm matches them and its border
/// spells them.
pub mod keys {
    use crate::hints::Key;

    pub const COLUMN: Key = crate::nav::SIDEWAYS.doing("column");
    pub const ITEM: Key = crate::nav::ROWS.doing("item");
    pub const JUMP: Key = Key::new(&["enter"], "jump to it");
    pub const DONE: Key = Key::new(&["cmd+d", "ctrl+d"], "done");
    pub const SNOOZE: Key = Key::new(&["cmd+z", "ctrl+z"], "snooze 1h");
    pub const BACK: Key = crate::nav::CLOSE.doing("back to the grid");
    /// The CALENDAR's.
    pub const DAY: Key = crate::nav::PANELS.doing("day");
    pub const PICK: Key = Key::new(&["space"], "pick for takeaways");
    pub const ALWAYS: Key = Key::new(&["a"], "always read the series");
    pub const OPEN: Key = Key::new(&["enter"], "place takeaways");

    #[cfg(test)]
    #[test]
    fn every_board_key_parses() {
        for key in [
            COLUMN, ITEM, JUMP, DONE, SNOOZE, BACK, DAY, PICK, ALWAYS, OPEN,
        ] {
            assert!(key.parses(), "{:?}", key.chords);
        }
    }
}

/// What the search field says before anything is typed.
pub const SEARCH: &str = "type to jump to any project, session, PR, issue or message";

/// A section's heading and the blank row under it.
const HEAD: u16 = 2;
/// The line under the CALENDAR's selected meeting that spells its keys.
const KEYS_LINE: u16 = 1;
/// A card: its two lines and the blank row after it.
const CARD: u16 = 3;
/// The blank row between two sections of a column.
const GAP: u16 = 1;

/// One stop of a column's cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// A card, by its index in [`Board::cards`].
    Card(usize),
    /// A folded section's `+N more  →`: → or Enter unfolds it.
    More(Section),
    /// A CALENDAR meeting, by its index in the shown day's rows.
    Meeting(usize),
}

/// One section as a column lays it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Laid {
    pub section: Section,
    /// Rows from the top of the column.
    pub top: u16,
    pub height: u16,
    /// Its cards that are drawn, by index into [`Board::cards`] — for the
    /// CALENDAR, its meetings, by index into the shown day's rows: every
    /// one when unfolded, which the draw then windows.
    pub cards: Vec<usize>,
    /// How many are folded into `+N more`.
    pub more: usize,
}

/// The board under `⌘K` while the query is empty.
#[derive(Debug, Clone, Default)]
pub struct Board {
    /// What is waiting, in board order, each section's cards together.
    pub cards: Vec<Card>,
    /// The column the cursor is in.
    pub column: usize,
    /// Each column's cursor, an index into its [`Board::slots`].
    rows: [usize; 3],
    /// The section `+N more  →` unfolded, which then has its column.
    pub expanded: Option<Section>,
    /// Each column's body height at the last draw.
    pub height: u16,
    /// Where each slot was drawn, for the pointer: `(rect, column, slot)`.
    pub hits: Vec<(Rect, usize, usize)>,
    /// The REPLY PANEL over the right two columns, while `r` has it up.
    pub reply: Option<super::reply::Panel>,
    /// The CALENDAR's days (`meetings::calendar`).
    pub calendar: Vec<super::meetings::CalDay>,
    /// The day it shows, an index into `calendar`.
    pub day: usize,
    /// A day was chosen since the board opened: a refresh keeps it,
    /// else it is today's.
    day_chosen: bool,
    /// Where each day's tab was drawn, for the pointer.
    pub day_hits: Vec<(Rect, usize)>,
}

/// The rows a section of `n` cards needs to show them all.
fn needs(n: usize) -> u16 {
    HEAD + if n == 0 { 1 } else { n as u16 * CARD - 1 }
}

/// The rows the CALENDAR needs for a day of `n` meetings: one each, and
/// the selected one's keys.
fn calendar_needs(n: usize) -> u16 {
    HEAD + n.max(1) as u16 + KEYS_LINE
}

/// How `height` rows are shared by a column's two sections needing
/// `need_a` and `need_b`: each its need while both fit, else the smaller
/// its need and the larger the rest, else half each.
fn split(height: u16, need_a: u16, need_b: u16) -> (u16, u16) {
    let avail = height.saturating_sub(GAP);
    let top = if need_a + need_b <= avail || need_a <= avail / 2 {
        need_a.min(avail)
    } else if need_b <= avail - avail / 2 {
        avail - need_b
    } else {
        avail / 2
    };
    (top, avail - top)
}

impl Board {
    /// Take a fresh snapshot of the cards, keeping the cursor on the card
    /// it was on when that card is still there.
    pub fn set_cards(&mut self, cards: Vec<Card>) {
        let kept: Vec<Option<CardKey>> = (0..3).map(|c| self.selected_key_in(c)).collect();
        self.cards = cards;
        for (column, key) in kept.into_iter().enumerate() {
            let slots = self.slots(column);
            let at = key.and_then(|key| {
                slots
                    .iter()
                    .position(|s| matches!(s, Slot::Card(i) if self.cards[*i].key == key))
            });
            self.rows[column] = at
                .unwrap_or(self.rows[column])
                .min(slots.len().saturating_sub(1));
        }
    }

    /// The cards of `section`, by index, in board order.
    pub fn section_cards(&self, section: Section) -> Vec<usize> {
        (0..self.cards.len())
            .filter(|&i| self.cards[i].section == section)
            .collect()
    }

    /// Take a fresh CALENDAR, on the day chosen, else today's.
    pub fn set_calendar(&mut self, days: Vec<super::meetings::CalDay>) {
        if !self.day_chosen {
            self.day = days.iter().position(|d| d.today).unwrap_or(0);
        }
        self.day = self.day.min(days.len().saturating_sub(1));
        // The cursor stays on its meeting when meetings come and go.
        let on = self.selected_meeting_in(2).map(|r| r.id.clone());
        self.calendar = days;
        let slots = self.slots(2);
        let found = on.and_then(|id| {
            slots.iter().position(
                |s| matches!(s, Slot::Meeting(i) if self.day_rows().get(*i).is_some_and(|r| r.id == id)),
            )
        });
        self.rows[2] = found.unwrap_or(self.rows[2].min(slots.len().saturating_sub(1)));
    }

    /// The meetings of the day the CALENDAR shows.
    pub fn day_rows(&self) -> &[super::meetings::CalRow] {
        self.calendar
            .get(self.day)
            .map_or(&[], |d| d.rows.as_slice())
    }

    /// `Tab` / `⇧Tab`, or a click on a day: the CALENDAR on another day,
    /// held at the ends; the cursor on its first meeting.
    pub fn show_day(&mut self, day: usize) {
        self.day = day.min(self.calendar.len().saturating_sub(1));
        self.day_chosen = true;
        if self.column != 2 {
            self.leave_column();
            self.column = 2;
        }
        let slots = self.slots(2);
        self.rows[2] = slots
            .iter()
            .position(|s| matches!(s, Slot::Meeting(_)))
            .unwrap_or(self.rows[2].min(slots.len().saturating_sub(1)));
    }

    /// The CALENDAR meeting under the cursor.
    pub fn selected_meeting(&self) -> Option<&super::meetings::CalRow> {
        self.selected_meeting_in(self.column)
    }

    /// The CALENDAR meeting under `column`'s cursor.
    fn selected_meeting_in(&self, column: usize) -> Option<&super::meetings::CalRow> {
        match self.slots(column).get(self.rows[column])? {
            Slot::Meeting(i) => self.day_rows().get(*i),
            _ => None,
        }
    }

    /// The board's count: every card on it.
    pub fn count(&self) -> usize {
        self.cards.len()
    }

    /// Column `column`'s sections as they are drawn in `self.height` rows.
    pub fn column_layout(&self, column: usize) -> Vec<Laid> {
        let sections = Column::ALL[column].sections();
        if let Some(open) = self.expanded.filter(|s| sections.contains(s)) {
            return vec![Laid {
                section: open,
                top: 0,
                height: self.height,
                cards: self.items(open),
                more: 0,
            }];
        }
        let heights: Vec<(u16, u16)> = match sections {
            [_] => vec![(0, self.height)],
            [a, b] => {
                let (top, bottom) = split(self.height, self.need(*a), self.need(*b));
                vec![(0, top), (top + GAP, bottom)]
            }
            _ => unreachable!("a column holds one or two sections"),
        };
        sections
            .iter()
            .zip(heights)
            .map(|(&section, (top, height))| {
                let mut cards = self.items(section);
                let mut more = 0;
                if self.need(section) > height {
                    // Room for the `+N more` row under the items that fit.
                    let shown = match section {
                        Section::Meetings => {
                            usize::from(height.saturating_sub(HEAD + KEYS_LINE + 1))
                        }
                        _ => usize::from(height.saturating_sub(HEAD + 1) / CARD),
                    };
                    more = cards.len().saturating_sub(shown);
                    cards.truncate(shown);
                }
                Laid {
                    section,
                    top,
                    height,
                    cards,
                    more,
                }
            })
            .collect()
    }

    /// What `section` lists, by index: its cards, or the CALENDAR's
    /// meetings of the shown day.
    fn items(&self, section: Section) -> Vec<usize> {
        match section {
            Section::Meetings => (0..self.day_rows().len()).collect(),
            _ => self.section_cards(section),
        }
    }

    /// The rows `section` needs to show everything.
    fn need(&self, section: Section) -> u16 {
        match section {
            Section::Meetings => calendar_needs(self.day_rows().len()),
            _ => needs(self.section_cards(section).len()),
        }
    }

    /// Column `column`'s cursor stops, top to bottom.
    pub fn slots(&self, column: usize) -> Vec<Slot> {
        self.column_layout(column)
            .into_iter()
            .flat_map(|laid| {
                let more = (laid.more > 0).then_some(Slot::More(laid.section));
                let item = match laid.section {
                    Section::Meetings => Slot::Meeting,
                    _ => Slot::Card,
                };
                laid.cards.into_iter().map(item).chain(more)
            })
            .collect()
    }

    /// The cursor's row in `column`.
    pub fn row(&self, column: usize) -> usize {
        self.rows[column]
    }

    /// The slot the cursor is on, if its column has any.
    pub fn selected_slot(&self) -> Option<Slot> {
        self.slots(self.column).get(self.rows[self.column]).copied()
    }

    /// The card the cursor is on.
    pub fn selected(&self) -> Option<&Card> {
        match self.selected_slot()? {
            Slot::Card(i) => self.cards.get(i),
            Slot::More(_) | Slot::Meeting(_) => None,
        }
    }

    fn selected_key_in(&self, column: usize) -> Option<CardKey> {
        match self.slots(column).get(self.rows[column])? {
            Slot::Card(i) => self.cards.get(*i).map(|c| c.key.clone()),
            Slot::More(_) | Slot::Meeting(_) => None,
        }
    }

    /// ↑/↓: the cursor `delta` rows along its column, held at the ends.
    pub fn step(&mut self, delta: i64) {
        let len = self.slots(self.column).len();
        self.rows[self.column] =
            crate::app::clamp_selection(self.rows[self.column] as i64 + delta, len);
    }

    /// Put the cursor on `row` of `column` — a click.
    pub fn select(&mut self, column: usize, row: usize) {
        if column != self.column {
            self.leave_column();
        }
        self.column = column.min(2);
        let len = self.slots(self.column).len();
        self.rows[self.column] = crate::app::clamp_selection(row as i64, len);
    }

    /// ←/→: on `+N more` → unfolds the section; in an unfolded one ←
    /// folds it back; else the cursor goes to the next column that way,
    /// held at the ends.
    pub fn sideways(&mut self, right: bool) {
        match self.selected_slot() {
            Some(Slot::More(section)) if right => return self.expand(section),
            _ if !right && self.expanded_here() => {
                self.collapse();
                return;
            }
            _ => {}
        }
        let to = if right {
            (self.column + 1).min(2)
        } else {
            self.column.saturating_sub(1)
        };
        if to != self.column {
            self.leave_column();
            self.column = to;
        }
    }

    /// Unfold `section`: it takes its column, the cursor where `+N more`
    /// was — on the first card it had folded away.
    pub fn expand(&mut self, section: Section) {
        let folded_at = self
            .column_layout(self.column)
            .into_iter()
            .find(|laid| laid.section == section)
            .map_or(0, |laid| laid.cards.len());
        self.expanded = Some(section);
        self.rows[self.column] = folded_at;
    }

    fn expanded_here(&self) -> bool {
        self.expanded
            .is_some_and(|s| s.column() == Column::ALL[self.column])
    }

    fn collapse(&mut self) {
        if let Some(section) = self.expanded.take() {
            // Back on the section's `+N more`, or its last card shown.
            let slots = self.slots(self.column);
            self.rows[self.column] = slots
                .iter()
                .position(|s| *s == Slot::More(section))
                .unwrap_or(self.rows[self.column].min(slots.len().saturating_sub(1)));
        }
    }

    fn leave_column(&mut self) {
        if self.expanded_here() {
            self.collapse();
        }
    }
}

/// The board's keys line, on its bottom border — the REPLY PANEL's while
/// it is up.
pub fn hints(board: &Board) -> Vec<Hint> {
    if board.reply.is_some() {
        return super::reply::hints();
    }
    if let Some(row) = board.selected_meeting() {
        let mut hints = vec![keys::DAY.hint(), keys::ITEM.hint()];
        if !row.earlier {
            hints.push(keys::PICK.hint().kept());
            hints.push(keys::ALWAYS.hint());
        }
        if row.keys.iter().any(|(k, _)| *k == "enter") {
            hints.push(keys::OPEN.hint());
        }
        hints.push(keys::BACK.hint().kept());
        return hints;
    }
    vec![
        Hint::new("type", "to jump"),
        keys::COLUMN.hint(),
        keys::ITEM.hint(),
        keys::JUMP.hint().kept(),
        keys::DONE.hint(),
        keys::SNOOZE.hint(),
        super::reply::keys::REPLY.hint(),
        keys::BACK.hint().kept(),
    ]
}

/// A card's glyph and its color: what kind of thing waits.
fn glyph(card: &Card, th: Theme) -> (&'static str, ratatui::style::Color) {
    if let Some(mark) = card.mark {
        return mark;
    }
    match card.section {
        Section::Agents => match card.urgency {
            super::agents::CRASHED => ("✕", th.err),
            super::agents::WAITING => ("●", th.err),
            super::agents::PLAN_PARKED => ("○", th.muted),
            _ => ("●", th.done),
        },
        Section::Linear => ("◇", th.merged),
        Section::CodeReviews => ("↗", th.muted),
        Section::Slack => ("#", th.muted),
        Section::Meetings => ("▸", th.muted),
    }
}

/// Draw the board over `area`: the frame, the header row with the search
/// field and, on its right, the next meeting (`▸ Standup in 12m · Teams`,
/// `crate::microsoft::next_meeting`), and the three columns. Writes back
/// where it drew.
pub fn draw(
    f: &mut Frame,
    board: &mut Board,
    query: &TextInput,
    meeting: Option<&str>,
    area: Rect,
    th: Theme,
) {
    let inner = crate::ui::render_modal_frame(f, area, "", &hints(board), th);
    if inner.height < 4 || inner.width < 12 {
        return;
    }
    // The header: `Needs you  3   type to jump…`.
    let count = board.count();
    let count_color = if count > 0 { th.err } else { th.ok };
    let lead = vec![
        Span::styled(
            " Needs you",
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("  {count}"), Style::default().fg(count_color)),
        Span::raw("    "),
    ];
    let lead_w: u16 = lead.iter().map(|s| s.width() as u16).sum();
    f.render_widget(
        Paragraph::new(Line::from(lead)),
        Rect { height: 1, ..inner },
    );
    let meeting_w = meeting.map_or(0, |m| m.chars().count() as u16 + 2);
    if let Some(meeting) = meeting.filter(|_| lead_w + meeting_w < inner.width) {
        f.render_widget(
            Paragraph::new(Span::styled(meeting, Style::default().fg(th.muted)))
                .alignment(ratatui::layout::Alignment::Right),
            Rect {
                x: inner.right().saturating_sub(meeting_w),
                width: meeting_w - 1,
                height: 1,
                ..inner
            },
        );
    }
    let search = Rect {
        x: inner.x + lead_w,
        y: inner.y,
        width: inner.width.saturating_sub(lead_w + meeting_w),
        height: 1,
    };
    f.render_widget(
        Paragraph::new(crate::ui::search_line(query, SEARCH, search, th)),
        search,
    );

    // A cell in from the frame on either side.
    let body = Rect {
        x: inner.x + 1,
        y: inner.y + 2,
        width: inner.width.saturating_sub(2),
        height: inner.height.saturating_sub(2),
    };
    board.height = body.height;
    board.hits.clear();
    let gutter = 2;
    let width = body.width.saturating_sub(gutter * 2) / 3;
    // The REPLY PANEL takes the right two columns' room.
    let columns = if board.reply.is_some() { 1 } else { 3 };
    if let Some(panel) = &mut board.reply {
        let x = body.x + width + gutter;
        let room = Rect {
            x,
            width: body.right().saturating_sub(x),
            ..body
        };
        super::reply::draw(f, panel, room, th);
    }
    for column in 0..columns {
        let x = body.x + column as u16 * (width + gutter);
        let col = Rect {
            x,
            width: if column == 2 {
                body.right().saturating_sub(x)
            } else {
                width
            },
            ..body
        };
        draw_column(f, board, column, col, th);
    }
}

fn draw_column(f: &mut Frame, board: &mut Board, column: usize, area: Rect, th: Theme) {
    let focused = board.column == column;
    let cursor = board.row(column);
    let now = Utc::now();
    let mut slot = 0;
    for laid in board.column_layout(column) {
        let top = area.y + laid.top;
        let bottom = (top + laid.height).min(area.bottom());
        if laid.section == Section::Meetings {
            let at = Spot {
                column,
                focused,
                cursor,
                slot,
            };
            slot += draw_calendar(
                f,
                board,
                &laid,
                Rect {
                    y: top,
                    height: bottom - top,
                    ..area
                },
                at,
                th,
            );
            continue;
        }
        let mut y = top;
        let total = board.section_cards(laid.section).len();
        let heading = vec![
            Span::styled(
                laid.section.title(),
                Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                if total > 0 {
                    format!("  {total}")
                } else {
                    String::new()
                },
                Style::default().fg(th.dim),
            ),
        ];
        f.render_widget(
            Paragraph::new(Line::from(heading)),
            Rect {
                y,
                height: 1,
                ..area
            },
        );
        y += HEAD;
        if laid.cards.is_empty() && laid.more == 0 {
            f.render_widget(
                Paragraph::new(Span::styled(
                    crate::ui::truncate(laid.section.empty(), usize::from(area.width)),
                    Style::default().fg(th.dim),
                )),
                Rect {
                    y: y.min(bottom.saturating_sub(1)),
                    height: 1,
                    ..area
                },
            );
            continue;
        }
        // An unfolded section windows its cards on the cursor.
        let fit = usize::from(bottom.saturating_sub(y) + 1) / usize::from(CARD);
        let first = if board.expanded == Some(laid.section) {
            crate::app::window_start(cursor.saturating_sub(slot), fit.max(1))
        } else {
            0
        };
        for (n, &i) in laid.cards.iter().enumerate() {
            let this = slot + n;
            if n < first {
                continue;
            }
            if y + 2 > bottom {
                break;
            }
            let rect = Rect {
                y,
                height: 2,
                ..area
            };
            draw_card(f, &board.cards[i], rect, focused && cursor == this, now, th);
            board.hits.push((rect, column, this));
            y += CARD;
        }
        slot += laid.cards.len();
        if laid.more > 0 {
            let rect = Rect {
                y: y.min(bottom.saturating_sub(1)),
                height: 1,
                ..area
            };
            let spans = vec![Span::styled(
                format!("+{} more  →", laid.more),
                Style::default().fg(th.dim),
            )];
            crate::ui::render_row(f, rect, spans, focused && cursor == slot, true, th);
            board.hits.push((rect, column, slot));
            slot += 1;
        }
    }
}

/// Where a section sits among its column's cursor stops.
#[derive(Clone, Copy)]
struct Spot {
    column: usize,
    focused: bool,
    cursor: usize,
    /// The section's first slot.
    slot: usize,
}

/// A CALENDAR row's mark colour.
fn tone_color(tone: super::meetings::Tone, th: Theme) -> ratatui::style::Color {
    use super::meetings::Tone;
    match tone {
        Tone::Read => th.done,
        Tone::Picked => th.accent,
        Tone::Failed => th.err,
        Tone::Quiet | Tone::Off => th.dim,
    }
}

/// Draw the CALENDAR in `area`: its heading with the days on the right,
/// the shown day's meetings one a line, and under the selected one its
/// keys. The slots it used.
fn draw_calendar(
    f: &mut Frame,
    board: &mut Board,
    laid: &Laid,
    area: Rect,
    at: Spot,
    th: Theme,
) -> usize {
    board.day_hits.clear();
    let bottom = area.bottom();
    // The heading: `CALENDAR  pick meetings for takeaways   Mon Tue …`.
    let tabs: Vec<(String, usize, bool, bool, bool)> = board
        .calendar
        .iter()
        .enumerate()
        .map(|(i, d)| {
            (
                d.label.clone(),
                i,
                i == board.day,
                d.today,
                d.rows.is_empty(),
            )
        })
        .collect();
    let tabs_w: u16 = tabs
        .iter()
        .map(|(l, ..)| l.chars().count() as u16 + 2)
        .sum();
    let title = "CALENDAR";
    let note = "  pick meetings for takeaways";
    let room = area.width.saturating_sub(tabs_w + 1);
    let mut heading = vec![Span::styled(
        title,
        Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
    )];
    if usize::from(room) >= title.len() + note.chars().count() {
        heading.push(Span::styled(note, Style::default().fg(th.dim)));
    }
    f.render_widget(
        Paragraph::new(Line::from(heading)),
        Rect { height: 1, ..area },
    );
    if tabs_w + (title.len() as u16) < area.width {
        let mut x = area.right() - tabs_w;
        for (label, i, shown, today, empty) in tabs {
            let w = label.chars().count() as u16 + 2;
            let style = if shown {
                Style::default()
                    .fg(th.on_accent)
                    .bg(th.accent)
                    .add_modifier(Modifier::BOLD)
            } else if today {
                Style::default()
                    .fg(th.text)
                    .add_modifier(Modifier::UNDERLINED)
            } else if empty {
                Style::default().fg(th.faint)
            } else {
                Style::default().fg(th.muted)
            };
            let rect = Rect {
                x,
                width: w,
                height: 1,
                ..area
            };
            f.render_widget(
                Paragraph::new(Span::styled(format!(" {label} "), style)),
                rect,
            );
            board.day_hits.push((rect, i));
            x += w;
        }
    }
    let mut y = area.y + HEAD;
    let rows = board.day_rows().to_vec();
    if rows.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(
                "Nothing on the calendar",
                Style::default().fg(th.dim),
            )),
            Rect {
                y: y.min(bottom.saturating_sub(1)),
                height: 1,
                ..area
            },
        );
        return 0;
    }
    let fit = usize::from(bottom.saturating_sub(y + KEYS_LINE)).max(1);
    let first = if board.expanded == Some(Section::Meetings) {
        crate::app::window_start(at.cursor.saturating_sub(at.slot), fit)
    } else {
        0
    };
    for (n, &i) in laid.cards.iter().enumerate() {
        let this = at.slot + n;
        if n < first {
            continue;
        }
        if y + 1 > bottom {
            break;
        }
        let row = &rows[i];
        let selected = at.focused && at.cursor == this;
        let rect = Rect {
            y,
            height: 1,
            ..area
        };
        let color = tone_color(row.tone, th);
        let always = if row.always { " ↻" } else { "" };
        // The marker gutter, the time and its gap, the mark and its space,
        // the status and its gap.
        let status_w = row.status.chars().count();
        let room = usize::from(area.width).saturating_sub(
            1 + row.time.chars().count() + 2 + 2 + status_w + 2 + always.chars().count(),
        );
        let subject = crate::ui::truncate(&row.subject, room);
        let pad = room.saturating_sub(subject.chars().count());
        let subject_color = if row.tone == super::meetings::Tone::Off {
            th.dim
        } else {
            th.text
        };
        let spans = vec![
            Span::styled(row.time.clone(), Style::default().fg(th.dim)),
            Span::raw("  "),
            Span::styled(format!("{} ", row.glyph), Style::default().fg(color)),
            Span::styled(subject, Style::default().fg(subject_color)),
            Span::styled(always, Style::default().fg(th.merged)),
            Span::raw(" ".repeat(pad + 2)),
            Span::styled(row.status.clone(), Style::default().fg(color)),
        ];
        crate::ui::render_row(f, rect, spans, selected, true, th);
        board.hits.push((rect, at.column, this));
        y += 1;
        // The selected meeting's keys, on the line under it.
        if selected && !row.keys.is_empty() && y < bottom {
            let mut keys = vec![Span::raw(" ".repeat(1 + row.time.chars().count() + 2))];
            for (key, what) in &row.keys {
                keys.push(Span::styled(
                    format!(" {key} "),
                    Style::default()
                        .fg(th.on_accent)
                        .bg(th.accent)
                        .add_modifier(Modifier::BOLD),
                ));
                keys.push(Span::styled(
                    format!(" {what}   "),
                    Style::default().fg(th.muted),
                ));
            }
            f.render_widget(
                Paragraph::new(Line::from(keys)),
                Rect {
                    y,
                    height: 1,
                    ..area
                },
            );
            y += KEYS_LINE;
        }
    }
    let mut used = laid.cards.len();
    if laid.more > 0 {
        let this = at.slot + used;
        let rect = Rect {
            y: y.min(bottom.saturating_sub(1)),
            height: 1,
            ..area
        };
        let spans = vec![Span::styled(
            format!("+{} more  →", laid.more),
            Style::default().fg(th.dim),
        )];
        crate::ui::render_row(f, rect, spans, at.focused && at.cursor == this, true, th);
        board.hits.push((rect, at.column, this));
        used += 1;
    }
    used
}

fn draw_card(
    f: &mut Frame,
    card: &Card,
    rect: Rect,
    selected: bool,
    now: chrono::DateTime<Utc>,
    th: Theme,
) {
    let (mark, color) = glyph(card, th);
    let age = crate::hosts::ago_short((now - card.since).num_seconds());
    // The marker column, the glyph and its space, the age and its gap.
    let room = usize::from(rect.width).saturating_sub(4 + age.chars().count() + 2);
    let title = crate::ui::truncate(&card.title, room);
    let pad = room.saturating_sub(title.chars().count());
    let first = vec![
        Span::styled(format!("{mark} "), Style::default().fg(color)),
        Span::styled(title, Style::default().fg(th.text)),
        Span::raw(" ".repeat(pad + 2)),
        Span::styled(age, Style::default().fg(th.dim)),
    ];
    let sub = crate::ui::truncate(&card.sub, usize::from(rect.width).saturating_sub(4));
    let second = vec![
        Span::raw("  "),
        Span::styled(sub, Style::default().fg(th.dim)),
    ];
    crate::ui::render_row_lines(f, rect, vec![first, second], selected, true, th);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::needs_you::model::CardTarget;
    use chrono::DateTime;

    fn cards(section: Section, n: usize) -> Vec<Card> {
        (0..n)
            .map(|i| {
                Card::new(
                    section,
                    CardTarget::Meeting {
                        id: format!("{section:?}{i}"),
                    },
                    format!("card {i}"),
                    "",
                    DateTime::from_timestamp(i as i64, 0).unwrap(),
                    0,
                )
            })
            .collect()
    }

    fn board(height: u16, sections: &[(Section, usize)]) -> Board {
        let mut board = Board {
            height,
            ..Board::default()
        };
        board.set_cards(sections.iter().flat_map(|(s, n)| cards(*s, *n)).collect());
        board
    }

    #[test]
    fn a_section_that_does_not_fit_folds_into_more() {
        // 20 rows: a heading, then six cards of three rows and the `+N`.
        let b = board(20, &[(Section::Agents, 9)]);
        let laid = &b.column_layout(0)[0];
        assert_eq!((laid.cards.len(), laid.more), (5, 4));
        assert_eq!(b.slots(0).last(), Some(&Slot::More(Section::Agents)));
        // Everything fits: no `+N more`.
        let b = board(40, &[(Section::Agents, 9)]);
        assert_eq!(b.column_layout(0)[0].more, 0);
    }

    #[test]
    fn two_sections_share_a_column_the_small_one_whole() {
        let b = board(30, &[(Section::Linear, 1), (Section::CodeReviews, 20)]);
        let laid = b.column_layout(1);
        assert_eq!(laid[0].more, 0, "the one issue shows whole");
        assert_eq!(laid[1].top, needs(1) + GAP);
        assert!(laid[1].more > 0, "the reviews fold");
    }

    #[test]
    fn right_on_more_unfolds_and_left_folds_back() {
        let mut b = board(20, &[(Section::Agents, 9)]);
        b.step(100);
        assert_eq!(b.selected_slot(), Some(Slot::More(Section::Agents)));
        b.sideways(true);
        assert_eq!(b.expanded, Some(Section::Agents));
        assert_eq!(b.selected().map(|c| c.title.as_str()), Some("card 5"));
        assert_eq!(b.slots(0).len(), 9, "every card, no `+N more`");
        b.sideways(false);
        assert_eq!(b.expanded, None);
        assert_eq!(b.selected_slot(), Some(Slot::More(Section::Agents)));
        assert_eq!(b.column, 0);
    }

    #[test]
    fn the_arrows_walk_columns_and_items_held_at_the_ends() {
        let mut b = board(
            40,
            &[
                (Section::Agents, 2),
                (Section::Linear, 1),
                (Section::CodeReviews, 1),
            ],
        );
        b.sideways(false);
        assert_eq!(b.column, 0);
        b.step(1);
        assert_eq!(b.selected().map(|c| c.title.as_str()), Some("card 1"));
        b.sideways(true);
        b.step(1);
        assert_eq!(b.selected().map(|c| c.section), Some(Section::CodeReviews));
        b.sideways(true);
        b.sideways(true);
        assert_eq!(b.column, 2);
        assert_eq!(b.selected(), None, "nothing in Slack or meetings");
    }

    #[test]
    fn a_refresh_keeps_the_cursor_on_its_card() {
        let mut b = board(40, &[(Section::Agents, 3)]);
        b.step(2);
        let key = b.selected().unwrap().key.clone();
        let mut fresh = cards(Section::Agents, 3);
        fresh.rotate_left(2);
        b.set_cards(fresh);
        assert_eq!(b.selected().map(|c| &c.key), Some(&key));
    }

    /// The header carries the next meeting on its right, and nothing
    /// there without one.
    #[test]
    fn the_header_names_the_next_meeting() {
        use ratatui::backend::TestBackend;
        let draw_with = |meeting: Option<&str>| {
            let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20)).unwrap();
            let mut b = board(0, &[]);
            terminal
                .draw(|f| {
                    let area = f.area();
                    draw(
                        f,
                        &mut b,
                        &TextInput::new(),
                        meeting,
                        area,
                        Theme::default(),
                    )
                })
                .unwrap();
            let buf = terminal.backend().buffer().clone();
            (0..100u16)
                .map(|x| buf[(x, 1)].symbol().to_string())
                .collect::<String>()
        };
        let header = draw_with(Some("▸ Standup in 12m · Teams"));
        assert!(
            header.trim_end().ends_with("▸ Standup in 12m · Teams │"),
            "{header}"
        );
        assert!(header.contains("type to jump"), "{header}");
        assert!(!draw_with(None).contains('▸'));
    }

    fn day(label: &str, today: bool, rows: &[(&str, &str)]) -> super::super::meetings::CalDay {
        use super::super::meetings::{CalDay, CalRow, Tone};
        CalDay {
            label: label.into(),
            today,
            rows: rows
                .iter()
                .map(|(id, status)| CalRow {
                    id: (*id).into(),
                    time: "09:45".into(),
                    subject: format!("{id} sync"),
                    always: false,
                    glyph: "✓",
                    tone: Tone::Read,
                    status: (*status).into(),
                    keys: vec![
                        ("space", "don't read it".into()),
                        ("enter", "place its takeaways".into()),
                    ],
                    earlier: false,
                })
                .collect(),
        }
    }

    /// The CALENDAR opens on today, one cursor stop a meeting under Slack;
    /// Tab walks the days, the cursor on the new day's first meeting.
    #[test]
    fn the_calendar_shows_today_and_tab_walks_the_days() {
        let mut b = board(40, &[(Section::Slack, 1)]);
        b.set_calendar(vec![
            day("Mon", false, &[("standup", "")]),
            day("Tue", true, &[("retro", "3 to place"), ("demo", "")]),
            day("Wed", false, &[]),
        ]);
        assert_eq!(b.day, 1, "today");
        assert_eq!(
            b.slots(2),
            [Slot::Card(0), Slot::Meeting(0), Slot::Meeting(1)]
        );
        b.sideways(true);
        b.sideways(true);
        b.step(1);
        assert_eq!(b.selected_meeting().map(|r| r.id.as_str()), Some("retro"));
        let hints: Vec<String> = hints(&b).iter().map(|h| format!("{h:?}")).collect();
        assert!(
            hints.iter().any(|h| h.contains("pick for takeaways")),
            "{hints:?}"
        );
        b.show_day(0);
        assert_eq!(b.selected_meeting().map(|r| r.id.as_str()), Some("standup"));
        // A refresh keeps the day chosen; past the end it holds.
        b.set_calendar(vec![
            day("Mon", false, &[("standup", "")]),
            day("Tue", true, &[]),
        ]);
        assert_eq!(b.day, 0);
        b.show_day(9);
        assert_eq!(b.day, 1);
        assert_eq!(b.selected_meeting(), None, "nothing on that day");
    }

    /// A refresh that adds a meeting above the cursor keeps it on its own.
    #[test]
    fn a_refresh_keeps_the_calendar_cursor_on_its_meeting() {
        let mut b = board(40, &[]);
        b.set_calendar(vec![day("Mon", true, &[("retro", ""), ("demo", "")])]);
        b.column = 2;
        b.step(1);
        assert_eq!(b.selected_meeting().map(|r| r.id.as_str()), Some("demo"));
        b.set_calendar(vec![day(
            "Mon",
            true,
            &[("early", ""), ("retro", ""), ("demo", "")],
        )]);
        assert_eq!(b.selected_meeting().map(|r| r.id.as_str()), Some("demo"));
    }

    /// Drawn: the heading with the days, one line a meeting with what
    /// became of it, and the selected one's keys under it.
    #[test]
    fn the_calendar_draws_a_line_a_meeting_and_the_selected_ones_keys() {
        use ratatui::backend::TestBackend;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(150, 24)).unwrap();
        let mut b = board(0, &[]);
        b.set_calendar(vec![
            day("Mon", true, &[("retro", "3 to place"), ("demo", "")]),
            day("Tue", false, &[]),
        ]);
        b.column = 2;
        terminal
            .draw(|f| {
                let area = f.area();
                draw(f, &mut b, &TextInput::new(), None, area, Theme::default())
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let text: String = (0..24u16)
            .map(|y| {
                (0..150u16)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        assert!(text.contains("CALENDAR"), "{text}");
        assert!(text.contains(" Mon  Tue "), "{text}");
        assert!(text.contains("✓ retro sync"), "{text}");
        assert!(text.contains("3 to place"), "{text}");
        assert!(text.contains(" space  don't read it"), "{text}");
        assert_eq!(b.day_hits.len(), 2);
        assert_eq!(b.hits.iter().filter(|(_, c, _)| *c == 2).count(), 2);
    }

    #[test]
    fn every_section_says_it_is_empty_in_the_same_words() {
        for section in Section::ALL {
            let words = section.empty();
            assert!(
                words.starts_with("No ") && words.ends_with(" waiting for you"),
                "{words}"
            );
        }
    }
}
