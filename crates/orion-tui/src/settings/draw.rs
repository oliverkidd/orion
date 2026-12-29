//! SETTINGS as drawn: the menu and its filter on the left, a rule, and the
//! page on the right — its name, its tabs, its rows, and whatever is open
//! under the one the cursor is on — with what that row does along the
//! bottom. The window keeps its size whatever it shows, so walking the
//! menu moves nothing but the page. A terminal too narrow for both panels
//! shows the one with the keys.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

use super::pages::{self, Item, Page, Row, Set, Value};
use super::{hints, page, tab, Open, SettingsView, Side, Target};
use crate::app::{App, NoticeLevel, Overlay};
use crate::config::Config;
use crate::theme::Theme;
use crate::ui::{cells, render_row, truncate_cells};

const WIDEST: u16 = 114;
const TALLEST: u16 = 36;
const MENU_W: u16 = 33;
/// Narrower than this inside, the panels take turns: the page's share has
/// to hold the Shortcuts tabs.
const BOTH_FROM: u16 = MENU_W + BETWEEN + 50;
/// The rule between the panels, and the gap either side of it.
const BETWEEN: u16 = 3;
/// The most lines a typed row's text runs to on the page.
const TEXT_LINES: usize = 3;
/// The rows along the bottom: a gap, then two of explanation.
const EXPLAIN_H: u16 = 3;
/// The label column, the widest label fitted between these.
const LABEL_W: std::ops::RangeInclusive<usize> = 16..=32;
const LABEL_GAP: usize = 2;
const FILTER: &str = "Type to find a setting";
/// Cells a row's bar spends before and after what it says.
const GUTTER: usize = 2;

/// Draws, and notes what a click on each part of it lands on.
struct Pen<'a, 'b> {
    f: &'a mut Frame<'b>,
    th: Theme,
    targets: Vec<(Rect, Target)>,
}

pub fn draw(f: &mut Frame, app: &mut App, view: &SettingsView, th: Theme) {
    let screen = f.area();
    let area = crate::ui::centered_rect(
        screen,
        screen.width.saturating_sub(4).min(WIDEST),
        screen.height.saturating_sub(2).min(TALLEST),
    );
    let cfg = Config::load();
    let page = page(app, &cfg);
    let tab = tab(app, &page);
    let items = pages::items(app, &cfg, &page, tab);
    let rows = pages::rows(items.clone());
    let at = super::cursor(app, &page, &rows);
    let row = rows.get(at);
    let gone;
    let view = match (&view.opened_on, row) {
        (Some((its_page, set)), Some(row))
            if view.open.is_some() && (*its_page != page || *set != row.set) =>
        {
            let mut shut = view.clone();
            shut.open = None;
            shut.warn(super::act::GONE);
            gone = shut;
            &gone
        }
        _ => view,
    };

    let keys = hints(app, view, &page, row);
    let inner = frame(f, area, &keys, th);
    let (body, explain) = (
        Rect {
            height: inner.height.saturating_sub(EXPLAIN_H),
            ..inner
        },
        Rect {
            y: inner.y + inner.height.saturating_sub(EXPLAIN_H - 1),
            height: (EXPLAIN_H - 1).min(inner.height),
            ..inner
        },
    );
    let (says, tone) = match &view.notice {
        Some((text, NoticeLevel::Warn)) => (text.clone(), th.warn),
        Some((text, NoticeLevel::Info)) => (text.clone(), th.muted),
        None => {
            let text = row.map_or("", |row| row.explain.as_str());
            (crate::hints::expand(text, &app.keymap), th.dim)
        }
    };
    crate::hints::draw_explain_as(f, explain, &says, Style::default().fg(tone));

    let both = body.width >= BOTH_FROM;
    let side = app.settings.side;
    let menu_w = if both { MENU_W } else { body.width };
    let left = Rect {
        width: menu_w,
        ..body
    };
    let right = match both {
        true => Rect {
            x: body.x + MENU_W + 2,
            width: body.width - MENU_W - BETWEEN,
            ..body
        },
        false => body,
    };
    let mut pen = Pen {
        f,
        th,
        targets: Vec::new(),
    };
    let mut tops = (view.menu_top, view.page_top);
    if both || side == Side::Menu {
        tops.0 = menu(&mut pen, app, &cfg, view, &page, left);
    }
    if both {
        let rule: Vec<Line> = (0..body.height).map(|_| Line::from("│")).collect();
        let at = Rect {
            x: body.x + MENU_W,
            width: 1,
            ..body
        };
        pen.f.render_widget(
            Paragraph::new(rule).style(Style::default().fg(th.faint)),
            at,
        );
    }
    if both || side == Side::Page {
        let shown = Shown {
            page: &page,
            tab,
            items: &items,
            rows: &rows,
            at,
        };
        tops.1 = draw_page(&mut pen, app, &cfg, view, &shown, right);
    }
    let targets = pen.targets;
    if let Some(Overlay::Settings(v)) = &mut app.overlay {
        v.area = area;
        v.targets = targets;
        v.open = view.open.clone();
        v.notice = view.notice.clone();
        (v.menu_top, v.page_top) = tops;
        v.drawn = Some((page, tab));
    }
}

/// The window's frame, config.json's path at its top right; the rect
/// inside it.
fn frame(f: &mut Frame, area: Rect, keys: &[crate::hints::Hint], th: Theme) -> Rect {
    f.render_widget(Clear, area);
    let path = crate::paths_util::tilde(
        &orion_core::paths::config_path(),
        orion_core::env::home_dir().as_deref(),
    );
    let path = crate::ui::truncate_left(&path, usize::from(area.width).saturating_sub(16));
    let block = crate::ui::modal_block(" Settings ", th).title(
        Line::from(Span::styled(
            format!(" {path} "),
            Style::default().fg(th.dim),
        ))
        .right_aligned(),
    );
    let block = crate::hints::modal_block(block, keys, area.width, th);
    let inner = block.inner(area);
    f.render_widget(block, area);
    inner
}

/// `left`, then `right` at the far end of `width` cells; the left gives
/// way first, so what is pinned right stays.
fn apart(mut left: Vec<Span<'static>>, right: Span<'static>, width: usize) -> Vec<Span<'static>> {
    let pinned = cells(&right.content);
    let gap = usize::from(pinned > 0);
    let mut room = width.saturating_sub(pinned + gap);
    for span in &mut left {
        let text = truncate_cells(&span.content, room);
        room = room.saturating_sub(cells(&text));
        span.content = text.into();
    }
    left.push(Span::raw(" ".repeat(room + gap)));
    left.push(right);
    left
}

fn heading(text: &str, th: Theme) -> Line<'static> {
    Line::from(Span::styled(
        format!(" {text}"),
        Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
    ))
}

// ---- the menu ----

/// One line of the menu.
enum MenuLine {
    Blank,
    Heading(&'static str),
    Entry(usize),
}

/// The filter and, under it, the pages or what the filter found. How far
/// it is scrolled.
fn menu(
    pen: &mut Pen,
    app: &App,
    cfg: &Config,
    view: &SettingsView,
    page: &Page,
    area: Rect,
) -> usize {
    let th = pen.th;
    let keyed = app.settings.side == Side::Menu && view.open.is_none();
    let field = crate::ui::field_after(area, 1);
    let line = match keyed {
        true => crate::ui::search_line(&view.query, FILTER, field, th),
        false => crate::ui::search_line_idle(&view.query, FILTER, field, th),
    };
    pen.f.render_widget(Paragraph::new(line), field);
    pen.targets.push((
        Rect {
            height: area.height.min(1),
            ..area
        },
        Target::Filter,
    ));
    let list = Rect {
        y: area.y + area.height.min(2),
        height: area.height.saturating_sub(2),
        ..area
    };
    if view.searching() {
        return results(pen, app, cfg, view, list, keyed);
    }

    let all = pages::pages(app, cfg);
    let mut lines = Vec::new();
    for (at, page) in all.iter().enumerate() {
        let section = page.section();
        if at == 0 || all[at - 1].section() != section {
            if at > 0 {
                lines.push(MenuLine::Blank);
            }
            lines.push(MenuLine::Heading(section.title()));
        }
        lines.push(MenuLine::Entry(at));
    }
    let on = lines
        .iter()
        .position(|l| matches!(l, MenuLine::Entry(at) if all[*at] == *page))
        .unwrap_or(0);
    // Its section's heading with the first page under it.
    let first = match on {
        0 | 1 => 0,
        on if matches!(lines[on - 1], MenuLine::Heading(_)) => on - 1,
        on => on,
    };
    let heights = vec![1; lines.len()];
    let (top, shown) = crate::ui::stacked_rows(&heights, first, on, view.menu_top, list);
    for (i, rect) in shown {
        match lines[i] {
            MenuLine::Blank => {}
            MenuLine::Heading(title) => pen
                .f
                .render_widget(Paragraph::new(heading(title, th)), rect),
            MenuLine::Entry(at) => {
                let entry = &all[at];
                let state = Span::styled(entry.state(app, cfg), Style::default().fg(th.dim));
                let spans = apart(named(app, cfg, entry, th), state, room(rect));
                render_row(pen.f, rect, spans, i == on, keyed, th);
                pen.targets.push((rect, Target::Page(entry.clone())));
            }
        }
    }
    top
}

/// The cells a row's bar leaves for what it says.
fn room(rect: Rect) -> usize {
    usize::from(rect.width).saturating_sub(GUTTER)
}

/// A page's name in the menu, an account's behind its badge.
fn named(app: &App, cfg: &Config, page: &Page, th: Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if let Page::Account(id) = page {
        if let Some(tag) = crate::claude_accounts::tag_of(id) {
            spans.extend([crate::ui::chip(&tag, None, th), Span::raw(" ")]);
        }
    }
    let color = match page {
        Page::AddAccount => th.muted,
        _ => th.text,
    };
    spans.push(Span::styled(
        page.name(app, cfg),
        Style::default().fg(color),
    ));
    spans
}

/// What the filter found, each with where it is.
fn results(
    pen: &mut Pen,
    app: &App,
    cfg: &Config,
    view: &SettingsView,
    area: Rect,
    keyed: bool,
) -> usize {
    let th = pen.th;
    if view.hits.is_empty() {
        crate::ui::empty_list_row(pen.f, area, " Nothing by that name", th);
        return 0;
    }
    let heights = vec![1; view.hits.len()];
    let (top, shown) = crate::ui::stacked_rows(&heights, view.hit, view.hit, view.menu_top, area);
    for (i, rect) in shown {
        let hit = &view.hits[i];
        let name = match hit.row {
            None => named(app, cfg, &hit.page, th),
            Some(_) => vec![Span::styled(
                hit.label.clone(),
                Style::default().fg(th.text),
            )],
        };
        // Where it is gives way to what it is.
        let taken: usize = name.iter().map(|s| cells(&s.content)).sum();
        let within = truncate_cells(&hit.within, room(rect).saturating_sub(taken + 2).max(6));
        let within = Span::styled(within, Style::default().fg(th.dim));
        let spans = apart(name, within, room(rect));
        render_row(pen.f, rect, spans, i == view.hit, keyed, th);
        pen.targets.push((rect, Target::Hit(i)));
    }
    top
}

// ---- the page ----

/// The page on show, read once a frame.
struct Shown<'a> {
    page: &'a Page,
    tab: usize,
    items: &'a [Item],
    rows: &'a [Row],
    /// The row the cursor is on.
    at: usize,
}

/// One line of the page under its heading.
enum PageLine {
    Blank,
    Heading(String),
    /// A warning, or a question under its row.
    Says(String, Color),
    Row(usize),
    /// More of what the row above is set to.
    More(String),
    /// An option of the open list, by its place in it.
    Option(usize),
}

/// The page: its heading, its tabs, then its rows. How far it is scrolled.
fn draw_page(
    pen: &mut Pen,
    app: &App,
    cfg: &Config,
    view: &SettingsView,
    shown: &Shown,
    area: Rect,
) -> usize {
    let th = pen.th;
    let list = page_head(pen, app, cfg, shown, area);
    let label_w = shown
        .rows
        .iter()
        .map(|row| cells(&row.label))
        .max()
        .unwrap_or(0)
        .clamp(*LABEL_W.start(), *LABEL_W.end())
        .min(usize::from(list.width) / 2);
    let (lines, first, on) = page_lines(view, shown, list.width, label_w, th);
    let prev = match &view.drawn {
        Some((page, tab)) if page == shown.page && *tab == shown.tab => view.page_top,
        _ => 0,
    };
    let heights = vec![1; lines.len()];
    let (top, visible) = crate::ui::stacked_rows(&heights, first, on, prev, list);
    let keyed = app.settings.side == Side::Page;
    let pick = match &view.open {
        Some(Open::Pick(pick)) => Some(pick),
        _ => None,
    };
    let options = pick.map(super::Pick::shown).unwrap_or_default();
    for (i, rect) in visible {
        match &lines[i] {
            PageLine::Blank => {}
            PageLine::Heading(title) => pen
                .f
                .render_widget(Paragraph::new(heading(title, th)), rect),
            PageLine::Says(text, color) => {
                let line = Line::from(Span::styled(
                    format!("   {text}"),
                    Style::default().fg(*color),
                ));
                pen.f.render_widget(Paragraph::new(line), rect);
            }
            PageLine::More(text) => {
                let lead = " ".repeat(label_w + LABEL_GAP + 1);
                let line = Line::from(Span::styled(
                    format!("{lead}{text}"),
                    Style::default().fg(th.text),
                ));
                pen.f.render_widget(Paragraph::new(line), rect);
            }
            PageLine::Row(at) => {
                let on = *at == shown.at;
                let row = &shown.rows[*at];
                let open = view.open.as_ref().filter(|_| on);
                // The bar is the open list's while there is one.
                let keyed = keyed && !matches!(open, Some(Open::Pick(_)));
                draw_row(pen, app, row, rect, label_w, (on, keyed), open);
                pen.targets.push((rect, Target::Row(row.set.clone())));
            }
            PageLine::Option(at) => {
                let Some(pick) = pick else { continue };
                let Some(choice) = options.get(*at).copied() else {
                    continue;
                };
                let lead = (label_w + LABEL_GAP).min(room(rect) / 2) as u16;
                let rect = Rect {
                    x: rect.x + lead,
                    width: rect.width - lead,
                    ..rect
                };
                let mut label = truncate_cells(&choice.label, room(rect).saturating_sub(2));
                if choice.word.eq_ignore_ascii_case(&pick.now) {
                    label.push_str(" ✓");
                }
                let color = match shown.rows[shown.at].set {
                    Set::Colour => tint(&choice.word),
                    _ => th.text,
                };
                let spans = vec![Span::styled(label, Style::default().fg(color))];
                render_row(pen.f, rect, spans, *at == pick.at, true, th);
                pen.targets.push((rect, Target::Option(*at)));
            }
        }
    }
    top
}

/// A badge colour by its index, as its option is drawn.
fn tint(word: &str) -> Color {
    let tints = crate::theme::ACCOUNT_TINTS;
    tints[word.parse::<usize>().unwrap_or(0) % tints.len()]
}

/// The page's name, what goes beside it, and its tabs; the rest of the
/// area, for its rows.
fn page_head(pen: &mut Pen, app: &App, cfg: &Config, shown: &Shown, area: Rect) -> Rect {
    let th = pen.th;
    let (title, beside) = shown.page.heading(app, cfg);
    let width = usize::from(area.width).saturating_sub(1);
    let title = truncate_cells(&title, width);
    let left = width.saturating_sub(cells(&title) + 2);
    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            title,
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(truncate_cells(&beside, left), Style::default().fg(th.dim)),
    ]);
    let row = |y: u16| Rect {
        y: area.y + y.min(area.height),
        height: 1.min(area.height.saturating_sub(y)),
        ..area
    };
    pen.f.render_widget(Paragraph::new(line), row(0));
    let tabs = shown.page.tabs();
    let mut used = 2;
    if !tabs.is_empty() {
        let at = row(1);
        let (strip, hits) = crate::ui::tab_strip(
            at.x,
            at.width,
            tabs.iter().map(String::as_str),
            shown.tab,
            false,
            th,
        );
        pen.f.render_widget(Paragraph::new(Line::from(strip)), at);
        for (tab, (from, to)) in hits.into_iter().enumerate() {
            let rect = Rect {
                x: from,
                width: to.saturating_sub(from),
                ..at
            };
            pen.targets.push((rect, Target::Tab(tab)));
        }
        used = 3;
    }
    Rect {
        y: area.y + area.height.min(used),
        height: area.height.saturating_sub(used),
        ..area
    }
}

/// The page's lines, and the span of them to keep on screen: the cursor's
/// row with the heading over it, down to the end of what is open under it.
fn page_lines(
    view: &SettingsView,
    shown: &Shown,
    width: u16,
    label_w: usize,
    th: Theme,
) -> (Vec<PageLine>, usize, usize) {
    let value_w = usize::from(width).saturating_sub(GUTTER + label_w + LABEL_GAP);
    let wrap = |text: &str| {
        let width = usize::from(width).saturating_sub(5).max(8);
        crate::pr_preview::wrap(text, width)
    };
    let mut lines = Vec::new();
    let (mut at, mut first, mut on) = (0, 0, 0);
    for item in shown.items {
        match item {
            Item::Heading(title) => {
                if !lines.is_empty() {
                    lines.push(PageLine::Blank);
                }
                lines.push(PageLine::Heading(title.clone()));
            }
            Item::Note(text) => lines.extend(
                wrap(text)
                    .into_iter()
                    .map(|line| PageLine::Says(line, th.warn)),
            ),
            Item::Row(row) => {
                if at == shown.at {
                    on = lines.len();
                    first = lines
                        .iter()
                        .rposition(|line| matches!(line, PageLine::Row(_)))
                        .map_or(0, |above| above + 1);
                }
                lines.push(PageLine::Row(at));
                let from = lines.len();
                match view.open.as_ref().filter(|_| at == shown.at) {
                    Some(Open::Pick(pick)) => {
                        let n = pick.shown().len();
                        lines.extend((0..n).map(PageLine::Option));
                        if n == 0 {
                            lines.push(PageLine::Says("Nothing by that name".into(), th.dim));
                        }
                        on = from + pick.at.min(n.saturating_sub(1));
                    }
                    Some(Open::Ask(asked)) => {
                        let says = wrap(&asked.says).into_iter();
                        lines.extend(says.map(|line| PageLine::Says(line, th.warn)));
                        on = lines.len() - 1;
                    }
                    Some(Open::Type(_)) => {}
                    None => {
                        let more = text_lines(row, value_w).into_iter().skip(1);
                        lines.extend(more.map(PageLine::More));
                        if at == shown.at {
                            on = lines.len() - 1;
                        }
                    }
                }
                at += 1;
            }
        }
    }
    (lines, first, on)
}

/// What a typed row holds, on as many lines `room` cells wide as it is
/// given; one line, or none, for any other row.
fn text_lines(row: &Row, room: usize) -> Vec<String> {
    let Value::Text(text) = &row.value else {
        return Vec::new();
    };
    let mut lines = crate::pr_preview::wrap(text.trim(), room);
    if lines.len() > TEXT_LINES {
        let rest = lines.split_off(TEXT_LINES - 1).join(" ");
        lines.push(truncate_cells(&rest, room));
    }
    lines
}

/// One row: its label, then what it is set to — or the line being typed
/// there.
fn draw_row(
    pen: &mut Pen,
    app: &App,
    row: &Row,
    rect: Rect,
    label_w: usize,
    (on, keyed): (bool, bool),
    open: Option<&Open>,
) {
    let th = pen.th;
    let label = truncate_cells(&row.label, label_w);
    let pad = label_w + LABEL_GAP - cells(&label);
    let color = if row.destructive() { th.err } else { th.text };
    let mut spans = vec![
        Span::styled(label, Style::default().fg(color)),
        Span::raw(" ".repeat(pad)),
    ];
    let lead = label_w + LABEL_GAP;
    let typing = match open {
        Some(Open::Type(input)) => Some(input),
        Some(Open::Pick(pick)) if !pick.typed.is_empty() => Some(&pick.typed),
        _ => None,
    };
    if let Some(input) = typing {
        // The row's bar starts a cell in.
        let field = crate::ui::field_after(rect, lead + 1);
        spans.extend(crate::ui::input_spans(input, field, th.accent, th));
        render_row(pen.f, rect, spans, on, keyed, th);
        return;
    }
    spans.extend(value(app, row, room(rect).saturating_sub(lead), th));
    render_row(pen.f, rect, spans, on, keyed, th);
}

/// What a row is set to, as it reads, in `room` cells.
fn value(app: &App, row: &Row, room: usize, th: Theme) -> Vec<Span<'static>> {
    let one = |text: &str, color: Color| {
        vec![Span::styled(
            truncate_cells(text, room),
            Style::default().fg(color),
        )]
    };
    let plain = if row.untouched { th.dim } else { th.text };
    match &row.value {
        Value::Switch(true) => vec![
            Span::styled("● ", Style::default().fg(th.ok)),
            Span::styled("on", Style::default().fg(th.text)),
        ],
        Value::Switch(false) => one("○ off", th.dim),
        Value::Pick(now) => {
            let color = match (&row.set, &app.settings.page) {
                (Set::Colour, Page::Account(id)) => {
                    crate::claude_accounts::tag_of(id).map_or(th.text, |tag| tag.color())
                }
                _ => plain,
            };
            vec![
                Span::styled(
                    truncate_cells(now, room.saturating_sub(2)),
                    Style::default().fg(color),
                ),
                Span::styled(" ▾", Style::default().fg(th.dim)),
            ]
        }
        Value::Text(text) if text.trim().is_empty() => one("not set", th.dim),
        Value::Text(_) => one(
            text_lines(row, room).first().map_or("", String::as_str),
            plain,
        ),
        Value::Act(text) => one(text, th.muted),
        Value::Fact(text) => one(text, th.muted),
    }
}
