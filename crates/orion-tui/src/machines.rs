//! REMOTE MACHINES (`⌘⇧M`): reaching this Mac's orion from your other
//! laptops, and theirs from here. On the left this Mac, then the machines
//! `orion ssh` has been to or your tailnet knows (`remote_access`,
//! `hosts`), online first; on the right the selected one's page. This
//! Mac's is a checklist, `Enter` doing the next step missing. Another
//! machine's says how good the connection is before you make it: DIRECT,
//! or RELAYED through Tailscale's servers, which is what makes typing lag.
//!
//! `Enter` on a machine hands this terminal to `orion ssh` there and comes
//! back to this orion when it ends (`Exit::Ssh`). Over there the same key
//! is the way back ([`open`]), and a bar along the top says which machine
//! this is ([`draw_bar`]).
//!
//! The list is worked out on every draw, so a reading that lands while it
//! is up shows ([`refresh_in`] keeps them coming). The cursor is kept by
//! the machine it is on, not its place.
//!
//! INPUT PARITY, as in the AUTOMATIONS modal: a click on a row puts the
//! cursor there, and a click on the row it is on is `Enter`.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::{App, Overlay};
use crate::automations::view::spread;
use crate::hints::{self, Hint};
use crate::hosts::HostEntry;
use crate::keymap::Action;
use crate::remote_access::{self, Link, Peer, Status, Tailscale};
use crate::text_input::TextInput;
use crate::theme::Theme;

pub(crate) mod keys {
    use crate::hints::Key;

    pub const ROWS: Key = crate::nav::ROWS.also(&["k", "j"]);
    pub const NEXT_STEP: Key = Key::new(&["enter"], "next step");
    pub const CONNECT: Key = Key::new(&["enter"], "open");
    pub const ADD: Key = Key::new(&["a", "n"], "add");
    pub const EDIT: Key = Key::new(&["cmd+e", "e"], "edit");
    pub const FORGET: Key = Key::new(
        &["cmd+backspace", "d", "x", "backspace", "delete"],
        "forget",
    );
    pub const DISCONNECT: Key = Key::new(&["o"], "disconnect Tailscale");
    pub const SAVE: Key = Key::new(&["enter"], "save");
    pub const CANCEL: Key = crate::nav::CLOSE.doing("cancel");
    pub const CLOSE: Key = crate::nav::CLOSE.also(&["q"]);
    #[cfg(test)]
    pub const ALL: &[Key] = &[
        ROWS, NEXT_STEP, CONNECT, ADD, EDIT, FORGET, DISCONNECT, SAVE, CANCEL, CLOSE,
    ];
}

const WIDEST: u16 = 116;
const HEIGHT: u16 = 28;
const LEFT_W: u16 = 32;
const GAP: u16 = 3;
/// The column a page's values start in.
const VALUE_AT: usize = 14;
/// How often the readings are taken again while the screen is up, and while
/// only the bar is.
const REFRESH: Duration = Duration::from_secs(5);
const REFRESH_BAR: Duration = Duration::from_secs(30);

const EXPLAIN: &str = "Direct: the two machines talk straight to each other. Relayed: this network blocks that, so typing lags; another one, such as a phone hotspot, usually fixes it.";

/// What the cursor is on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Cursor {
    #[default]
    ThisMac,
    /// A machine, by its destination's label.
    Machine(String),
    Add,
}

/// A destination being typed, `user@host [dir]`.
#[derive(Debug, Clone)]
pub struct Editing {
    pub text: TextInput,
    /// The machine it changes; None adds one, and connects.
    pub of: Option<HostEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct MachinesView {
    pub cursor: Cursor,
    pub editing: Option<Editing>,
    /// The remembered destinations, most recent first.
    pub saved: Vec<HostEntry>,
    /// A word about the last thing tried, over the explanation.
    pub notice: Option<String>,
    /// The modal's rect and its rows', written back as it draws.
    pub area: Rect,
    hits: Vec<(Rect, Cursor)>,
}

/// One machine of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    /// Where `Enter` goes.
    pub dest: HostEntry,
    /// Remembered in `ssh_hosts.json`, rather than only on the tailnet.
    pub saved: bool,
    pub peer: Option<Peer>,
}

impl Machine {
    /// What it is called: its short tailnet name, else its address.
    pub fn name(&self) -> &str {
        match &self.peer {
            Some(peer) => peer.short(),
            None => self.dest.address(),
        }
    }

    /// Off the tailnet, and only reachable over it: a remembered short name
    /// may still answer on this network.
    fn offline(&self) -> bool {
        self.peer
            .as_ref()
            .is_some_and(|p| !p.online && p.name == self.dest.address())
    }

    fn cursor(&self) -> Cursor {
        Cursor::Machine(self.dest.label())
    }
}

/// The remembered destinations and the tailnet's machines as one list:
/// online ones, then those nobody can say of, then the offline, each in
/// the order it came.
pub fn machines(saved: &[HostEntry], status: Option<&Status>) -> Vec<Machine> {
    let peers: &[Peer] = match status.map(|s| &s.tailscale) {
        Some(Tailscale::On { peers, .. }) => peers,
        _ => &[],
    };
    let of = |entry: &HostEntry| {
        let host = entry.address();
        peers
            .iter()
            .find(|p| p.name == host || p.short() == host)
            .cloned()
    };
    let mut list: Vec<Machine> = saved
        .iter()
        .map(|entry| Machine {
            dest: entry.clone(),
            saved: true,
            peer: of(entry),
        })
        .collect();
    for peer in peers {
        if !list.iter().any(|m| m.peer.as_ref() == Some(peer)) {
            list.push(Machine {
                dest: HostEntry {
                    host: peer.name.clone(),
                    path: None,
                    last_used_ms: 0,
                },
                saved: false,
                peer: Some(peer.clone()),
            });
        }
    }
    list.sort_by_key(|m| match &m.peer {
        Some(peer) if peer.online => 0,
        None => 1,
        Some(_) => 2,
    });
    list
}

/// The steps that make this Mac reachable, in the order
/// [`remote_access::connect`] does them, and whether each is done.
fn steps(status: &Status) -> [(&'static str, bool); 4] {
    use Tailscale::*;
    let ts = &status.tailscale;
    [
        ("Install Tailscale", !matches!(ts, Missing)),
        ("Sign in to Tailscale", matches!(ts, Off | On { .. })),
        ("Connect to Tailscale", matches!(ts, On { .. })),
        ("Allow Remote Login", status.remote_login),
    ]
}

fn status(app: &App) -> Option<Status> {
    remote_access::current(app)
}

fn view(app: &App) -> Option<&MachinesView> {
    match &app.overlay {
        Some(Overlay::Machines(view)) => Some(view),
        _ => None,
    }
}

fn with_view(app: &mut App, change: impl FnOnce(&mut MachinesView)) {
    if let Some(Overlay::Machines(view)) = &mut app.overlay {
        change(view);
    }
}

fn list(app: &App) -> Vec<Machine> {
    view(app).map_or_else(Vec::new, |v| machines(&v.saved, status(app).as_ref()))
}

/// The row the cursor is on; this Mac when its machine has gone.
fn settled(cursor: &Cursor, list: &[Machine]) -> Cursor {
    match cursor {
        Cursor::Machine(_) if !list.iter().any(|m| m.cursor() == *cursor) => Cursor::ThisMac,
        _ => cursor.clone(),
    }
}

fn selected(app: &App) -> Option<Machine> {
    let cursor = view(app)?.cursor.clone();
    list(app).into_iter().find(|m| m.cursor() == cursor)
}

/// `⌘⇧M`: the screen — or, in an orion another machine opened over ssh,
/// the way back to that machine's own, this one's sessions left running.
pub fn open(app: &mut App) {
    if app.ssh_from.is_some() {
        app.should_quit = true;
        return;
    }
    let saved = crate::hosts::load();
    // On the machine you would most likely open: the first one that
    // isn't known to be off.
    let cursor = machines(&saved, status(app).as_ref())
        .first()
        .filter(|m| !m.offline())
        .map_or(Cursor::ThisMac, Machine::cursor);
    app.overlay = Some(Overlay::Machines(MachinesView {
        cursor,
        saved,
        ..MachinesView::default()
    }));
    app.dirty = true;
}

/// How long until the readings on screen should be taken again; None with
/// nothing showing them, or nobody looking.
pub fn refresh_in(app: &App) -> Option<Duration> {
    let up = view(app).is_some();
    ((up || app.ssh_from.is_some()) && !app.idle()).then_some(match up {
        true => REFRESH,
        false => REFRESH_BAR,
    })
}

pub fn handle_key(app: &mut App, key: KeyEvent) {
    app.dirty = true;
    if view(app).is_some_and(|v| v.editing.is_some()) {
        edit_key(app, key);
        return;
    }
    with_view(app, |v| v.notice = None);
    if keys::CLOSE.matches(&key) {
        app.overlay = None;
    } else if keys::ROWS.matches(&key) {
        let down = matches!(key.code, KeyCode::Down | KeyCode::Char('j'));
        step(app, down);
    } else if keys::ADD.matches(&key) {
        add(app);
    } else if keys::CONNECT.matches(&key) {
        enter(app);
    } else if keys::EDIT.matches(&key) {
        if let Some(machine) = selected(app) {
            with_view(app, |v| {
                v.editing = Some(Editing {
                    text: TextInput::from(machine.dest.label()),
                    of: Some(machine.dest),
                })
            });
        }
    } else if keys::FORGET.matches(&key) {
        forget(app);
    } else if keys::DISCONNECT.matches(&key) && on_this_mac(app) && connected(app) {
        let note = remote_access::disconnect();
        with_view(app, |v| v.notice = Some(note));
    }
}

/// Whether this Mac is on its tailnet.
fn connected(app: &App) -> bool {
    matches!(
        status(app),
        Some(Status {
            tailscale: Tailscale::On { .. },
            ..
        })
    )
}

fn on_this_mac(app: &App) -> bool {
    view(app).is_some_and(|v| v.cursor == Cursor::ThisMac)
}

fn edit_key(app: &mut App, key: KeyEvent) {
    if keys::CANCEL.matches(&key) {
        with_view(app, |v| v.editing = None);
        return;
    }
    if !keys::SAVE.matches(&key) {
        with_view(app, |v| {
            if let Some(editing) = &mut v.editing {
                editing.text.handle_key(&key);
            }
        });
        return;
    }
    let Some(Editing { text, of }) = view(app).and_then(|v| v.editing.clone()) else {
        return;
    };
    with_view(app, |v| v.editing = None);
    // Nothing typed is cancel, whichever it was.
    let Some(typed) = crate::hosts::parse_destination(&text) else {
        return;
    };
    match of {
        None => go(app, typed),
        Some(was) => {
            let entry = HostEntry {
                last_used_ms: was.last_used_ms,
                ..typed
            };
            crate::hosts::replace(&was, &entry);
            with_view(app, |v| {
                v.saved = crate::hosts::load();
                v.cursor = Cursor::Machine(entry.label());
            });
        }
    }
}

fn add(app: &mut App) {
    with_view(app, |v| {
        v.cursor = Cursor::Add;
        v.editing = Some(Editing {
            text: TextInput::new(),
            of: None,
        });
    });
}

fn step(app: &mut App, down: bool) {
    let list = list(app);
    let rows: Vec<Cursor> = std::iter::once(Cursor::ThisMac)
        .chain(list.iter().map(Machine::cursor))
        .chain([Cursor::Add])
        .collect();
    with_view(app, |v| {
        let at = settled(&v.cursor, &list);
        let at = rows.iter().position(|r| *r == at).unwrap_or(0);
        let to = match down {
            true => (at + 1).min(rows.len() - 1),
            false => at.saturating_sub(1),
        };
        v.cursor = rows[to].clone();
    });
}

/// `Enter`, or a click on the row the cursor is on.
fn enter(app: &mut App) {
    if view(app).is_some_and(|v| v.cursor == Cursor::Add) {
        add(app);
        return;
    }
    let Some(machine) = selected(app) else {
        let note = remote_access::connect(app);
        with_view(app, |v| v.notice = note);
        return;
    };
    if machine.offline() {
        let note = format!(
            "{} is offline: it may be asleep, or off your tailnet",
            machine.name()
        );
        with_view(app, |v| v.notice = Some(note));
        return;
    }
    go(app, machine.dest);
}

/// Hand the terminal to `orion ssh` there: this orion quits, the binary runs
/// it and opens orion again after (the daemon and its sessions stay up).
fn go(app: &mut App, to: HostEntry) {
    app.overlay = None;
    app.pending_ssh = Some(to);
    app.should_quit = true;
}

fn forget(app: &mut App) {
    let Some(machine) = selected(app) else {
        return;
    };
    if !machine.saved {
        with_view(app, |v| {
            v.notice = Some("It is listed because it is on your tailnet".into())
        });
        return;
    }
    crate::hosts::remove(&machine.dest);
    // The cursor to the row that takes its place.
    let list = list(app);
    let at = list.iter().position(|m| *m == machine).unwrap_or(0);
    let next = list
        .get(at + 1)
        .or(at.checked_sub(1).and_then(|i| list.get(i)));
    let cursor = next.map_or(Cursor::ThisMac, Machine::cursor);
    with_view(app, |v| {
        v.saved = crate::hosts::load();
        v.cursor = cursor;
    });
}

pub fn handle_mouse(app: &mut App, mouse: MouseEvent, at: Position) {
    let Some(v) = view(app) else {
        return;
    };
    // While a destination is typed the rows are out of reach.
    let editing = v.editing.is_some();
    let hit = v
        .hits
        .iter()
        .find(|(rect, _)| rect.contains(at))
        .map(|(_, row)| row.clone());
    let on_it = hit.as_ref() == Some(&v.cursor);
    match (mouse.kind, hit) {
        _ if editing => return,
        (MouseEventKind::ScrollUp, _) => step(app, false),
        (MouseEventKind::ScrollDown, _) => step(app, true),
        (MouseEventKind::Down(MouseButton::Left), Some(_)) if on_it => enter(app),
        (MouseEventKind::Down(MouseButton::Left), Some(row)) => with_view(app, |v| v.cursor = row),
        _ => return,
    }
    app.dirty = true;
}

pub fn hints(app: &App, view: &MachinesView) -> Vec<Hint> {
    if let Some(editing) = &view.editing {
        let save = match editing.of {
            Some(_) => keys::SAVE,
            None => keys::CONNECT.doing("connect"),
        };
        return vec![save.hint().kept(), keys::CANCEL.hint()];
    }
    let mut hints = vec![crate::nav::ROWS.hint()];
    match (&view.cursor, selected(app)) {
        (Cursor::Machine(_), Some(machine)) => {
            hints.push(keys::CONNECT.hint().kept());
            hints.push(keys::EDIT.hint());
            if machine.saved {
                hints.push(keys::FORGET.hint());
            }
            hints.push(keys::ADD.hint());
        }
        (Cursor::Add, _) => hints.push(keys::CONNECT.doing("type its address").hint().kept()),
        _ => {
            let status = status(app);
            if status
                .as_ref()
                .is_some_and(|s| steps(s).iter().any(|(_, done)| !done))
            {
                hints.push(keys::NEXT_STEP.hint().kept());
            }
            if connected(app) {
                hints.push(keys::DISCONNECT.hint());
            }
            hints.push(keys::ADD.hint());
        }
    }
    hints.push(crate::nav::CLOSE.hint());
    hints
}

// ---- drawing ----

/// A connection in words, and how loudly: gold when it will lag.
fn link_text(link: Link, th: Theme) -> (String, Color) {
    match link {
        Link { relayed: true, ms } => (format!("relayed · {ms} ms"), th.warn),
        Link { relayed: false, ms } => (format!("direct · {ms} ms"), th.ok),
    }
}

/// A machine's line under its name in the list, with its dot.
fn state(app: &App, machine: &Machine, th: Theme) -> (&'static str, String, Color) {
    match &machine.peer {
        Some(peer) if peer.online => match remote_access::link(app, &peer.name) {
            Some(link) => {
                let (text, color) = link_text(link, th);
                ("● ", format!("online · {text}"), color)
            }
            None => ("● ", "online".into(), th.ok),
        },
        Some(peer) => {
            let seen = peer
                .last_seen_ms
                .map(|at| crate::hosts::ago_label(orion_core::clock::now_ms() - at))
                .filter(|ago| !ago.is_empty())
                .map(|ago| format!(" · seen {ago}"))
                .unwrap_or_default();
            ("○ ", format!("offline{seen}"), th.dim)
        }
        None => ("● ", "by address".into(), th.dim),
    }
}

/// This Mac's line in the list.
fn this_mac(status: Option<&Status>, th: Theme) -> (&'static str, String, Color) {
    let Some(status) = status else {
        return ("○ ", "checking…".into(), th.dim);
    };
    let steps = steps(status);
    let done = steps.iter().filter(|(_, done)| *done).count();
    match &status.tailscale {
        _ if done == steps.len() => ("● ", "reachable".into(), th.ok),
        Tailscale::On { .. } => ("● ", "can reach others".into(), th.ok),
        _ => (
            "● ",
            format!("{done} of {} steps done", steps.len()),
            th.warn,
        ),
    }
}

pub fn draw(f: &mut Frame, app: &mut App, view: &MachinesView, th: Theme) {
    let screen = f.area();
    let area = crate::ui::centered_rect(
        screen,
        screen.width.saturating_sub(4).min(WIDEST),
        screen.height.saturating_sub(2).min(HEIGHT),
    );
    let status = status(app);
    let list = machines(&view.saved, status.as_ref());
    let cursor = settled(&view.cursor, &list);
    let keys = hints(app, view);
    let inner = crate::ui::render_modal_frame(f, area, " Remote Machines ", &keys, th);
    let explain = view.notice.as_deref().unwrap_or(EXPLAIN);
    let (body, explain_row) = hints::explain_area(explain, inner, 2);
    let tone = if view.notice.is_some() {
        th.warn
    } else {
        th.dim
    };
    hints::draw_explain_as(f, explain_row, explain, Style::default().fg(tone));

    let left_w = LEFT_W.min(body.width / 2);
    let left = Rect {
        width: left_w,
        ..body
    };
    let right = Rect {
        x: body.x + left_w + GAP,
        width: body.width.saturating_sub(left_w + GAP + 1),
        ..body
    };
    let mut hits = Vec::new();
    draw_list(
        f,
        app,
        left,
        view,
        &list,
        &cursor,
        status.as_ref(),
        th,
        &mut hits,
    );
    let machine = list.iter().find(|m| m.cursor() == cursor);
    let lines = match (&cursor, machine) {
        (_, Some(machine)) => machine_page(app, machine, right.width, th),
        (Cursor::Add, _) => add_page(th),
        _ => this_mac_page(app, status.as_ref(), right.width, th),
    };
    f.render_widget(Paragraph::new(lines), right);
    with_view(app, |v| {
        v.area = area;
        v.hits = hits;
        v.cursor = cursor;
    });
}

/// The list: a heading or a gap a line, a machine two, scrolled to keep
/// the cursor's in view.
#[allow(clippy::too_many_arguments)]
fn draw_list(
    f: &mut Frame,
    app: &App,
    area: Rect,
    view: &MachinesView,
    list: &[Machine],
    cursor: &Cursor,
    status: Option<&Status>,
    th: Theme,
    hits: &mut Vec<(Rect, Cursor)>,
) {
    let w = usize::from(area.width).saturating_sub(4);
    let entry = |name: &str, (dot, text, color): (&'static str, String, Color)| {
        vec![
            vec![
                Span::styled(dot, Style::default().fg(color)),
                Span::styled(crate::ui::truncate(name, w), Style::default().fg(th.text)),
            ],
            vec![
                Span::raw("  "),
                Span::styled(crate::ui::truncate(&text, w), Style::default().fg(color)),
            ],
        ]
    };
    let heading = |text: &str| {
        vec![vec![Span::styled(
            format!(" {text}"),
            Style::default().fg(th.dim),
        )]]
    };
    // Each block's lines are made only once it is known to show: a machine's
    // ask for its connection to be measured.
    type Block<'a> = (
        Option<Cursor>,
        u16,
        Box<dyn Fn() -> Vec<Vec<Span<'static>>> + 'a>,
    );
    let note = |text: &'static str| -> Block { (None, 1, Box::new(move || heading(text))) };
    let mut blocks: Vec<Block> = vec![
        note("THIS MAC"),
        (
            Some(Cursor::ThisMac),
            2,
            Box::new(|| entry(&app.hostname, this_mac(status, th))),
        ),
        note(""),
        note("YOUR OTHER MACHINES"),
    ];
    if list.is_empty() {
        blocks.extend(
            [
                "None yet. They show up here",
                "once both are on Tailscale.",
                "",
            ]
            .map(note),
        );
    }
    for machine in list {
        let lines = || {
            let name = match &machine.dest.path {
                Some(path) => format!("{}  {path}", machine.name()),
                None => machine.name().to_string(),
            };
            entry(&name, state(app, machine, th))
        };
        blocks.push((Some(machine.cursor()), 2, Box::new(lines)));
    }
    blocks.push((
        Some(Cursor::Add),
        2,
        Box::new(|| {
            entry(
                "Add by address",
                ("+ ", "one not on Tailscale".into(), th.dim),
            )
        }),
    ));

    let heights: Vec<u16> = blocks.iter().map(|(_, height, _)| *height).collect();
    let at = blocks
        .iter()
        .position(|(row, ..)| row.as_ref() == Some(cursor))
        .unwrap_or(0);
    let (_, shown) = crate::ui::stacked_rows(&heights, at, at, 0, area);
    for (i, rect) in shown {
        let (row, _, lines) = &blocks[i];
        match row {
            Some(row) => {
                let on = row == cursor;
                crate::ui::render_row_lines(f, rect, lines(), on, view.editing.is_none(), th);
                hits.push((rect, row.clone()));
            }
            None => {
                let lines: Vec<Line> = lines().into_iter().map(Line::from).collect();
                f.render_widget(Paragraph::new(lines), rect);
            }
        }
    }
    // The destination being typed, over the row it is for.
    if let Some(editing) = &view.editing {
        if let Some((rect, _)) = hits.iter().find(|(_, row)| row == cursor) {
            let row = Rect { height: 1, ..*rect };
            f.render_widget(ratatui::widgets::Clear, row);
            let mut spans = vec![Span::styled("+ ", Style::default().fg(th.accent))];
            spans.extend(crate::ui::input_spans(
                &editing.text,
                crate::ui::after_lead(row, 2),
                th.accent,
                th,
            ));
            f.render_widget(Paragraph::new(Line::from(spans)), row);
        }
    }
}

fn title(name: &str, state: String, color: Color, width: u16, th: Theme) -> Line<'static> {
    spread(
        vec![Span::styled(
            name.to_string(),
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        )],
        Span::styled(state, Style::default().fg(color)),
        usize::from(width),
    )
}

/// What `Enter` does here, as the button it is.
fn button(does: &str, th: Theme) -> Line<'static> {
    Line::from(Span::styled(
        format!(" {does}  {} ", keys::CONNECT.label()),
        Style::default()
            .bg(th.accent)
            .fg(th.on_accent)
            .add_modifier(Modifier::BOLD),
    ))
}

fn prose(text: &str, width: u16, color: Color) -> Vec<Line<'static>> {
    crate::pr_preview::wrap(text, usize::from(width).max(1))
        .into_iter()
        .map(|l| Line::from(Span::styled(l, Style::default().fg(color))))
        .collect()
}

fn this_mac_page(app: &App, status: Option<&Status>, width: u16, th: Theme) -> Vec<Line<'static>> {
    let (_, state, color) = this_mac(status, th);
    let mut lines = vec![title(&app.hostname, state, color, width, th)];
    lines.extend(prose(
        "Open the orion on this Mac from your other laptops.",
        width,
        th.muted,
    ));
    lines.push(Line::default());
    let Some(status) = status else {
        return lines;
    };
    let steps = steps(status);
    let next = steps.iter().position(|(_, done)| !done);
    for (i, (step, done)) in steps.iter().enumerate() {
        let (mark, color, note) = match (*done, next == Some(i)) {
            (true, _) => ("✓ ", th.ok, "done"),
            (false, true) => ("› ", th.accent, "next"),
            (false, false) => ("○ ", th.dim, ""),
        };
        let text = match next == Some(i) {
            true => Style::default().fg(th.text).add_modifier(Modifier::BOLD),
            false => Style::default().fg(th.text),
        };
        lines.push(spread(
            vec![
                Span::styled(mark, Style::default().fg(color)),
                Span::styled(*step, text),
            ],
            Span::styled(note, Style::default().fg(th.dim)),
            usize::from(width),
        ));
    }
    lines.push(Line::default());
    if let Some((step, _)) = next.map(|i| steps[i]) {
        lines.push(button(step, th));
        lines.push(Line::default());
    }
    let bold = |text: &'static str| {
        Line::from(Span::styled(
            text,
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        ))
    };
    lines.push(bold("Then, on your other laptop"));
    lines.extend(prose(
        "Open Remote Machines there and sign in to the same Tailscale account. This Mac appears in its list by itself. Remote Login is only needed on the one you connect to.",
        width,
        th.muted,
    ));
    lines.push(Line::default());
    lines.push(bold("Before you leave this Mac"));
    let away = hints::key_or(&app.keymap, Action::AwayToggle, "Away by hand");
    lines.extend(prose(
        &format!("Press {away} for away. It stays awake with its lid shut until you are back."),
        width,
        th.muted,
    ));
    lines
}

fn add_page(th: Theme) -> Vec<Line<'static>> {
    let muted = Style::default().fg(th.muted);
    vec![
        Line::from(Span::styled(
            "Add by address",
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled("Any machine you can ssh to.", muted)),
        Line::default(),
        button("Type its address", th),
        Line::default(),
        Line::from(Span::styled("name@address", Style::default().fg(th.text))),
        Line::from(Span::styled(
            "name@address ~/projects/app",
            Style::default().fg(th.text),
        )),
        Line::default(),
        Line::from(Span::styled(
            "orion is installed there if it is missing.",
            muted,
        )),
    ]
}

fn machine_page(app: &App, machine: &Machine, width: u16, th: Theme) -> Vec<Line<'static>> {
    let (word, color) = match &machine.peer {
        Some(peer) if peer.online => ("online", th.ok),
        Some(_) => ("offline", th.dim),
        None => ("", th.dim),
    };
    let mut lines = vec![title(machine.name(), word.into(), color, width, th)];
    let opened = match machine.dest.last_used_ms {
        0 => "Not opened from here yet".to_string(),
        at => format!(
            "Last opened {}",
            crate::hosts::ago_label(orion_core::clock::now_ms() - at)
        ),
    };
    lines.extend(prose(&opened, width, th.muted));
    lines.push(Line::default());
    if !machine.offline() {
        lines.push(button(&format!("Open orion on {}", machine.name()), th));
        lines.push(Line::default());
    }
    let edit = format!("{} edit", keys::EDIT.label());
    let mut fact = |label: &str, value: String, note: (String, Color)| {
        lines.push(spread(
            vec![
                Span::styled(format!("{label:<VALUE_AT$}"), Style::default().fg(th.dim)),
                Span::styled(value, Style::default().fg(th.text)),
            ],
            Span::styled(note.0, Style::default().fg(note.1)),
            usize::from(width),
        ));
    };
    if let Some(peer) = machine.peer.as_ref().filter(|p| p.online) {
        match remote_access::link(app, &peer.name) {
            Some(link) => {
                let note = match link.relayed {
                    true => ("typing will lag", th.warn),
                    false => ("good for typing", th.ok),
                };
                fact("Connection", link_text(link, th).0, (note.0.into(), note.1));
            }
            None => fact("Connection", "measuring…".into(), (String::new(), th.dim)),
        }
    }
    fact(
        "Address",
        machine.dest.address().into(),
        (String::new(), th.dim),
    );
    let user = match machine.dest.user() {
        Some(user) => user.to_string(),
        None => "your name on this Mac".into(),
    };
    fact("Log in as", user, (edit.clone(), th.dim));
    let dir = machine.dest.path.clone().unwrap_or_else(|| "~".into());
    fact("Start in", dir, (edit, th.dim));
    lines
}

/// The bar along the top of an orion opened from another machine: which
/// machine this is, how the connection is doing, and the way back.
pub fn draw_bar(f: &mut Frame, app: &App, row: Rect) {
    let Some(from) = &app.ssh_from else {
        return;
    };
    let th = app.theme;
    let mut left = vec![Span::styled(
        format!(" {}", app.hostname),
        Style::default().fg(th.text).add_modifier(Modifier::BOLD),
    )];
    if let Some(link) =
        remote_access::ssh_client().and_then(|client| remote_access::link(app, &client))
    {
        let (text, color) = link_text(link, th);
        left.push(Span::styled(
            format!("  {text}"),
            Style::default().fg(color),
        ));
    }
    let key = hints::key_or(&app.keymap, Action::Hosts, "");
    let back = Span::styled(
        format!("{key} back to {from} ").trim_start().to_string(),
        Style::default().fg(th.text),
    );
    f.render_widget(
        Paragraph::new(spread(left, back, usize::from(row.width)))
            .style(Style::default().bg(th.sel_bg)),
        row,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::{backend::TestBackend, Terminal};

    fn peer(name: &str, online: bool) -> Peer {
        Peer {
            name: format!("{name}.tail1.ts.net"),
            online,
            last_seen_ms: (!online).then(|| orion_core::clock::now_ms() - 2 * 86_400_000),
        }
    }

    fn on(peers: Vec<Peer>, remote_login: bool) -> Status {
        Status {
            tailscale: Tailscale::On {
                name: "home-mac.tail1.ts.net".into(),
                peers,
            },
            remote_login,
        }
    }

    /// The screen open over `saved` (newest first) and `status`.
    fn with_screen(saved: &[&str], status: Option<Status>, f: impl FnOnce(&mut App)) {
        let dir = tempfile::tempdir().unwrap();
        crate::hosts::with_hosts_path(dir.path().join("ssh_hosts.json"), || {
            for label in saved.iter().rev() {
                let entry = crate::hosts::parse_destination(label).unwrap();
                crate::hosts::record(&entry.host, entry.path.as_deref());
            }
            remote_access::set_for_test(status);
            let mut app = App::new();
            app.hostname = "home-mac".into();
            app.ssh_from = None;
            open(&mut app);
            f(&mut app);
            remote_access::set_for_test(None);
            remote_access::set_link_for_test(None);
        });
    }

    fn press(app: &mut App, code: KeyCode) {
        handle_key(app, KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn typed(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    fn screen(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let width = usize::from(buffer.area.width);
        let cells: Vec<&str> = buffer.content().iter().map(|c| c.symbol()).collect();
        cells
            .chunks(width)
            .map(|row| row.concat().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn cursor(app: &App) -> Cursor {
        view(app).unwrap().cursor.clone()
    }

    fn at(label: &str) -> Cursor {
        Cursor::Machine(label.into())
    }

    #[test]
    fn every_key_parses() {
        assert!(keys::ALL.iter().all(hints::Key::parses));
    }

    /// A remembered machine and its tailnet self are one row, and what you
    /// can open comes first.
    #[test]
    fn the_list_is_both_sources_online_first() {
        let saved: Vec<HostEntry> = ["me@old-box", "root@10.0.0.5 /srv", "me@work-mac"]
            .iter()
            .map(|l| crate::hosts::parse_destination(l).unwrap())
            .collect();
        let status = on(
            vec![
                peer("work-mac", true),
                peer("mini", true),
                peer("old-box", false),
            ],
            true,
        );
        let list = machines(&saved, Some(&status));
        let rows: Vec<(&str, bool)> = list.iter().map(|m| (m.name(), m.saved)).collect();
        assert_eq!(
            rows,
            [
                ("work-mac", true),
                ("mini", false),
                ("10.0.0.5", true),
                ("old-box", true)
            ]
        );
        assert_eq!(machines(&saved, None).len(), 3, "no Tailscale, no peers");
    }

    /// It opens on the machine you'd most likely want, says how good the
    /// way there is, and Enter goes.
    #[test]
    fn enter_opens_the_machine_under_the_cursor() {
        let status = on(vec![peer("work-mac", true), peer("old-box", false)], true);
        with_screen(&["me@work-mac /srv/app"], Some(status), |app| {
            assert_eq!(cursor(app), at("me@work-mac /srv/app"));
            assert!(screen(app).contains("measuring…"));
            remote_access::set_link_for_test(Some(Link {
                relayed: true,
                ms: 41,
            }));
            let text = screen(app);
            for want in [
                "Remote Machines",
                "Open orion on work-mac",
                "relayed · 41 ms",
                "typing will lag",
                "/srv/app",
                "Last opened just now",
                "offline · seen 2d ago",
            ] {
                assert!(text.contains(want), "{want}:\n{text}");
            }
            // One that's off says so instead.
            press(app, KeyCode::Down);
            press(app, KeyCode::Enter);
            assert!(!app.should_quit);
            assert!(screen(app).contains("old-box is offline"));
            press(app, KeyCode::Up);
            press(app, KeyCode::Enter);
            assert!(app.should_quit && app.overlay.is_none());
            let to = app.pending_ssh.take().unwrap();
            assert_eq!(to.label(), "me@work-mac /srv/app");
        });
    }

    /// With nothing to open it starts on this Mac's page, whose Enter does
    /// the next step.
    #[test]
    fn this_macs_page_walks_you_through_setting_it_up() {
        with_screen(&[], Some(on(Vec::new(), false)), |app| {
            assert_eq!(cursor(app), Cursor::ThisMac);
            let text = screen(app);
            for want in [
                "✓ Install Tailscale",
                "› Allow Remote Login",
                "None yet",
                "⌘⇧A",
            ] {
                assert!(text.contains(want), "{want}:\n{text}");
            }
            press(app, KeyCode::Char('o'));
            assert!(view(app).unwrap().notice.is_some());
            press(app, KeyCode::Enter);
            assert_eq!(crate::open_url::take_opened().len(), 1, "System Settings");
            assert!(screen(app).contains("Turn on Remote Login"));
            // Done while the screen is up: it shows.
            remote_access::set_for_test(Some(on(Vec::new(), true)));
            let text = screen(app);
            assert!(text.contains("✓ Allow Remote Login"), "{text}");
            assert!(text.contains("reachable"), "{text}");
        });
    }

    #[test]
    fn signed_out_there_is_nothing_to_disconnect() {
        let status = Status {
            tailscale: Tailscale::SignedOut,
            remote_login: true,
        };
        with_screen(&[], Some(status), |app| {
            assert!(screen(app).contains("2 of 4 steps done"));
            press(app, KeyCode::Char('o'));
            assert!(view(app).unwrap().notice.is_none());
        });
    }

    #[test]
    fn an_address_is_typed_and_opened() {
        with_screen(&["old@one"], None, |app| {
            press(app, KeyCode::Char('a'));
            typed(app, "qd@db /var");
            assert!(screen(app).contains("+ qd@db /var"));
            assert_eq!(crate::hosts::load().len(), 1, "d typed, nothing forgotten");
            press(app, KeyCode::Enter);
            assert!(app.should_quit);
            assert_eq!(app.pending_ssh.as_ref().unwrap().label(), "qd@db /var");
        });
        with_screen(&[], None, |app| {
            press(app, KeyCode::Char('a'));
            press(app, KeyCode::Enter);
            assert!(!app.should_quit, "nothing typed goes nowhere");
            press(app, KeyCode::Char('a'));
            typed(app, "x");
            press(app, crate::nav::CLOSE.chords()[0].code);
            assert!(view(app).unwrap().editing.is_none(), "Esc backs out of it");
        });
    }

    /// Who to log in as on a machine Tailscale listed: it is remembered.
    #[test]
    fn a_machine_is_edited_and_forgotten() {
        let status = on(vec![peer("work-mac", true)], true);
        with_screen(&["old@one"], Some(status), |app| {
            assert_eq!(cursor(app), at("work-mac.tail1.ts.net"));
            press(app, KeyCode::Char('d'));
            assert!(screen(app).contains("it is on your tailnet"));
            press(app, KeyCode::Char('e'));
            press(app, KeyCode::Home);
            typed(app, "me@");
            press(app, KeyCode::Enter);
            assert_eq!(cursor(app), at("me@work-mac.tail1.ts.net"));
            assert!(!app.should_quit);
            assert_eq!(crate::hosts::load().len(), 2);
            // Forgotten, it is on the tailnet still.
            press(app, KeyCode::Backspace);
            assert_eq!(crate::hosts::load().len(), 1);
            assert_eq!(list(app).len(), 2);
            assert_eq!(cursor(app), at("old@one"));
            press(app, KeyCode::Backspace);
            assert!(crate::hosts::load().is_empty());
            screen(app);
        });
    }

    #[test]
    fn a_click_puts_the_cursor_and_a_second_one_opens() {
        with_screen(&["new@two", "old@one"], None, |app| {
            screen(app);
            let row = |app: &App, row: &Cursor| {
                let v = view(app).unwrap();
                v.hits.iter().find(|(_, r)| r == row).unwrap().0
            };
            let rect = row(app, &at("old@one"));
            let click = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x + 1,
                row: rect.y + 1,
                modifiers: KeyModifiers::NONE,
            };
            let here = Position::new(click.column, click.row);
            handle_mouse(app, click, here);
            assert_eq!(cursor(app), at("old@one"));
            assert!(!app.should_quit);
            handle_mouse(app, click, here);
            assert_eq!(app.pending_ssh.as_ref().unwrap().host, "old@one");
        });
    }

    /// A list taller than the screen scrolls with the cursor, and a small
    /// window draws.
    #[test]
    fn a_long_list_scrolls() {
        let saved: Vec<String> = (0..20).map(|i| format!("me@box{i}")).collect();
        let saved: Vec<&str> = saved.iter().map(String::as_str).collect();
        with_screen(&saved, None, |app| {
            for _ in 0..19 {
                press(app, KeyCode::Down);
            }
            assert!(screen(app).contains("  by address"));
            assert_eq!(cursor(app), at("me@box19"));
            let v = view(app).unwrap();
            assert!(v.hits.iter().any(|(_, r)| *r == at("me@box19")));
            for (w, h) in [(20, 6), (50, 10), (3, 3)] {
                let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
                terminal.draw(|f| crate::ui::draw(f, app)).unwrap();
            }
        });
    }

    /// An orion opened from another machine says so along the top, and the
    /// screen's key goes back there.
    #[test]
    fn opened_from_another_machine_the_key_goes_back() {
        with_screen(&[], None, |app| {
            app.overlay = None;
            assert_eq!(refresh_in(app), None);
            app.ssh_from = Some("home-mac".into());
            app.hostname = "work-mac".into();
            remote_access::set_link_for_test(Some(Link {
                relayed: false,
                ms: 9,
            }));
            let text = screen(app);
            let bar = text.lines().next().unwrap();
            assert!(bar.starts_with(" work-mac  direct · 9 ms"), "{bar}");
            assert!(bar.ends_with("⌘⇧M back to home-mac"), "{bar}");
            assert!(refresh_in(app).is_some());
            app.away = true;
            assert_eq!(refresh_in(app), None, "nobody looking");
            open(app);
            assert!(app.should_quit && app.overlay.is_none());
            assert!(app.pending_ssh.is_none());
        });
    }
}
