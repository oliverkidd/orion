//! SETTINGS → PROJECTS: every project on the left, the settings of the one
//! under the cursor on the right — so a project more is a line more, not
//! another copy of every row.
//!
//! Two panels, walked as every modal's are (`nav`): `Tab` / `⇧Tab` and
//! Enter hand the keys from the list to the settings, `Tab` / `⇧Tab` and
//! Esc hand them back; `↑` / `↓` stay inside the panel that has them; `←` /
//! `→` walk the settings tabs from the list, which has no value to change,
//! and change the row's value in the settings. The one difference is the
//! overlay's own: `↑` off the first project steps onto the tab strip, as
//! it does off the first row of every tab.
//!
//! The cursor is one number, as on every settings tab: project ×
//! [`PROJECT_SETTINGS`]`.len()` + setting (`config::project_at`,
//! `config::setting_at`). So a row's Enter, its value's step and what the
//! overlay remembers are the shared ones (`event_loop`'s `SettingsCmd`),
//! and moving to another project keeps the cursor on the same setting.

use crate::app::{App, SettingsView};
use crate::config::{project_row, Config, SettingKind, PROJECT_SETTINGS};
use crate::hints::Hint;
use crate::theme::Theme;
use crate::ui::settings_keys;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use std::path::Path;

/// The tab's own keys: one table [`key_cmd`] matches and [`hints`] spells.
pub(crate) mod keys {
    use crate::hints::Key;

    pub const SIDE: Key = crate::nav::PANELS.doing("list / settings");
    pub const OPEN: Key = crate::nav::OPEN.doing("settings");
    pub const TABS: Key = crate::nav::SIDEWAYS.doing("tabs");
    pub const BACK: Key = crate::nav::CLOSE.doing("back");
    #[cfg(test)]
    pub const ALL: &[Key] = &[SIDE, OPEN, TABS, BACK];
}

/// What the line under the panels says while the list has the keys.
pub const EXPLAIN: &str = "Each project's own settings; a dim value is the default";

/// The list's narrowest and widest.
const LIST_MIN: usize = 16;
const LIST_MAX: usize = 28;
/// The rule between the panels, a cell either side of it.
const RULE_W: u16 = 3;
/// Narrower than this the two don't fit side by side: the panel with the
/// keys has the whole body.
const SPLIT_MIN: u16 = 64;
/// The label column: the longest label and a gap.
const LABEL_W: usize = 27;
/// The project's name, its path and a blank, over its settings.
const HEAD_ROWS: usize = 3;
/// The most lines **What it is** wraps to.
const ABOUT_LINES: usize = 3;

/// What a click lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// The project at this place in the tree.
    Project(usize),
    /// The row at this index of the tab.
    Setting(usize),
}

/// What a key asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    /// The keys to the settings (true) or back to the list.
    Side(bool),
    /// The cursor to this index of the tab.
    Move(usize),
    /// The settings tab before (-1) or after (1).
    Tab(i32),
    /// Up onto the tab strip.
    Strip,
    /// Nothing: a key only a setting has a use for, pressed in the list.
    Nothing,
}

/// What `key` asks for with the cursor at `selected` of `projects`
/// projects, `in_project` when the settings have the keys. None for a key
/// that is the overlay's or the row's own.
pub fn key_cmd(in_project: bool, selected: usize, projects: usize, key: &KeyEvent) -> Option<Cmd> {
    if projects == 0 {
        return None;
    }
    if crate::nav::panel(key).is_some() {
        return Some(Cmd::Side(!in_project));
    }
    let each = PROJECT_SETTINGS.len();
    let (project, row) = (selected / each, selected % each);
    let step = match key.code {
        KeyCode::Char('k') => Some(-1),
        KeyCode::Char('j') => Some(1),
        _ => crate::nav::row(key),
    };
    if in_project {
        return match step {
            Some(-1) => Some(Cmd::Move(project_row(project, row.saturating_sub(1)))),
            Some(_) => Some(Cmd::Move(project_row(project, (row + 1).min(each - 1)))),
            None => crate::nav::closes(key).then_some(Cmd::Side(false)),
        };
    }
    let sideways = match key.code {
        KeyCode::Char('h') => Some(-1),
        KeyCode::Char('l') => Some(1),
        _ => crate::nav::side(key),
    };
    match (step, sideways) {
        (Some(-1), _) if project == 0 => Some(Cmd::Strip),
        (Some(-1), _) => Some(Cmd::Move(selected - each)),
        (Some(_), _) if project + 1 < projects => Some(Cmd::Move(selected + each)),
        (Some(_), _) => Some(Cmd::Nothing),
        (None, Some(way)) => Some(Cmd::Tab(way)),
        (None, None) if keys::OPEN.matches(key) => Some(Cmd::Side(true)),
        (None, None) => {
            let overlays = [
                settings_keys::CLOSE,
                settings_keys::NEXT_TAB,
                settings_keys::PREV_TAB,
                settings_keys::RESET_ALL,
            ];
            let digit = matches!(key.code, KeyCode::Char('1'..='9'));
            (!digit && !overlays.iter().any(|k| k.matches(key))).then_some(Cmd::Nothing)
        }
    }
}

/// The keys on the frame while the list has them.
pub fn list_hints() -> Vec<Hint> {
    vec![
        keys::OPEN.hint().kept(),
        keys::SIDE.hint(),
        keys::TABS.hint(),
        settings_keys::RESET_ALL.hint(),
        settings_keys::CLOSE.hint(),
    ]
}

/// …and what follows a setting's own while the settings do.
pub fn panel_hints() -> [Hint; 2] {
    [keys::SIDE.hint(), keys::BACK.hint()]
}

/// The body rows the tab asks for: the list, or the settings at their
/// tallest, so moving down the list doesn't make the modal jump.
pub fn rows_wanted(app: &App) -> usize {
    let settings = HEAD_ROWS + PROJECT_SETTINGS.len() + ABOUT_LINES;
    app.tree.projects.len().max(settings)
}

/// A row's value for the project at `repo`.
fn value(app: &App, cfg: &Config, repo: &Path, kind: SettingKind) -> String {
    let own = cfg.project(repo);
    match kind {
        SettingKind::LinearKey => crate::linear::key_status(app, repo),
        SettingKind::About => crate::projects::label(app, cfg, repo),
        SettingKind::Knowledge => crate::config::on_off(cfg.knowledge_on(repo)).into(),
        SettingKind::BaseBranch if own.base_branch.trim().is_empty() => {
            crate::config::auto_base_label(repo)
        }
        kind => own.value_label(kind),
    }
}

/// Draw the tab in `body`; what a click there lands on.
pub fn draw(
    f: &mut Frame,
    app: &App,
    view: &SettingsView,
    cfg: &Config,
    body: Rect,
    th: Theme,
) -> Vec<(Rect, Hit)> {
    let mut hits = Vec::new();
    let projects = &app.tree.projects;
    if projects.is_empty() {
        let note = format!("   {}", crate::config::NO_PROJECTS);
        let note = crate::ui::truncate(&note, usize::from(body.width));
        f.render_widget(
            Paragraph::new(note).style(Style::default().fg(th.warn)),
            body,
        );
        return hits;
    }
    if body.width < SPLIT_MIN {
        match view.in_project {
            true => draw_settings(f, app, view, cfg, body, th, &mut hits),
            false => draw_list(f, app, view, body, th, &mut hits),
        }
        return hits;
    }
    let longest = projects.iter().map(|p| crate::ui::cells(&p.name)).max();
    // The mark's cell before the name, and one after it.
    let list_w = (longest.unwrap_or(0) + 2).clamp(LIST_MIN, LIST_MAX) as u16;
    let list = Rect {
        width: list_w,
        ..body
    };
    let settings = Rect {
        x: body.x + list_w + RULE_W,
        width: body.width - list_w - RULE_W,
        ..body
    };
    draw_list(f, app, view, list, th, &mut hits);
    let rule = Rect {
        x: list.x + list_w + 1,
        width: 1,
        ..body
    };
    let bars = vec![Line::from("│"); usize::from(body.height)];
    f.render_widget(
        Paragraph::new(bars).style(Style::default().fg(th.line)),
        rule,
    );
    draw_settings(f, app, view, cfg, settings, th, &mut hits);
    hits
}

/// The projects, a line each, the selected one kept in view.
fn draw_list(
    f: &mut Frame,
    app: &App,
    view: &SettingsView,
    area: Rect,
    th: Theme,
    hits: &mut Vec<(Rect, Hit)>,
) {
    let at = view.selected / PROJECT_SETTINGS.len();
    let first = crate::app::window_start(at, usize::from(area.height));
    let focused = !view.on_tabs && !view.in_project;
    let name_w = usize::from(area.width).saturating_sub(1);
    let shown = app.tree.projects.iter().enumerate().skip(first);
    for ((i, project), y) in shown.zip(area.y..area.bottom()) {
        let row = Rect {
            y,
            height: 1,
            ..area
        };
        let name = Span::styled(
            crate::ui::truncate_cells(&project.name, name_w),
            Style::default().fg(th.text),
        );
        crate::ui::render_row(f, row, vec![name], i == at, focused, th);
        hits.push((row, Hit::Project(i)));
    }
}

/// The selected project's name and path, then its settings.
fn draw_settings(
    f: &mut Frame,
    app: &App,
    view: &SettingsView,
    cfg: &Config,
    area: Rect,
    th: Theme,
    hits: &mut Vec<(Rect, Hit)>,
) {
    let each = PROJECT_SETTINGS.len();
    let (at, selected) = (view.selected / each, view.selected % each);
    let Some(project) = app.tree.projects.get(at) else {
        return;
    };
    let repo = &project.repo_path;
    let width = usize::from(area.width);
    let focused = !view.on_tabs && view.in_project;
    let own = cfg.project(repo);
    let harvested = crate::knowledge::harvested_here(repo);
    let rows: Vec<Vec<Vec<Span>>> = PROJECT_SETTINGS
        .iter()
        .map(|spec| {
            let value = value(app, cfg, repo, spec.kind);
            // A key found or not is never a default.
            let default = !spec.kind.is_status() && own.is_default(spec.kind, harvested);
            let style = Style::default().fg(if default { th.dim } else { th.accent });
            let label = Style::default().fg(th.text);
            if spec.kind == SettingKind::About {
                let mut lines = vec![vec![Span::styled(spec.label, label)]];
                lines.extend(
                    about_lines(&value, width.saturating_sub(4))
                        .into_iter()
                        .map(|line| vec![Span::styled(format!("  {line}"), style)]),
                );
                return lines;
            }
            let room = width.saturating_sub(1 + LABEL_W + 2);
            vec![vec![
                Span::styled(format!("{:<LABEL_W$}", spec.label), label),
                Span::styled(format!("[{}]", crate::ui::truncate(&value, room)), style),
            ]]
        })
        .collect();

    // The heading, cut to the name alone when the rows need its place.
    let height = usize::from(area.height);
    let needed: usize = rows.iter().map(Vec::len).sum();
    let head = match height >= HEAD_ROWS + needed {
        true => HEAD_ROWS,
        false => 1,
    };
    let path = crate::paths_util::tilde(repo, orion_core::env::home_dir().as_deref());
    let heading = [
        Line::from(Span::styled(
            format!(
                " {}",
                crate::ui::truncate_cells(&project.name, width.saturating_sub(1))
            ),
            Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            format!(
                " {}",
                crate::ui::truncate_left(&path, width.saturating_sub(1))
            ),
            Style::default().fg(th.dim),
        )),
    ];
    let heading: Vec<Line> = heading.into_iter().take(head).collect();
    f.render_widget(Paragraph::new(heading), area);

    // From the first row that leaves the selected one in view.
    let room = height.saturating_sub(head);
    let mut first = 0;
    while first < selected && rows[first..=selected].iter().map(Vec::len).sum::<usize>() > room {
        first += 1;
    }
    let mut y = area.y + head as u16;
    for (i, lines) in rows.into_iter().enumerate().skip(first) {
        let left = area.bottom().saturating_sub(y);
        if left == 0 {
            break;
        }
        let row = Rect {
            y,
            height: (lines.len() as u16).min(left),
            ..area
        };
        crate::ui::render_row_lines(f, row, lines, i == selected, focused, th);
        hits.push((row, Hit::Setting(project_row(at, i))));
        y += row.height;
    }
}

/// **What it is** wrapped to `width`, cut to [`ABOUT_LINES`].
fn about_lines(text: &str, width: usize) -> Vec<String> {
    let mut lines = crate::diff_doc::wrap_words(text, width.max(1));
    if lines.len() > ABOUT_LINES {
        lines.truncate(ABOUT_LINES);
        if let Some(last) = lines.last_mut() {
            *last = crate::ui::truncate(&format!("{} …", last.trim_end()), width);
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn ev(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn every_key_parses() {
        for key in keys::ALL {
            assert!(key.parses(), "{:?}", key.chords);
        }
    }

    /// `Tab` goes to the other panel and back from either; Enter only in,
    /// Esc only out — from the list Esc is the overlay's, which closes.
    #[test]
    fn the_panels_are_walked_as_every_modals_are() {
        for (key, list, settings) in [
            (KeyCode::Tab, Some(Cmd::Side(true)), Some(Cmd::Side(false))),
            (
                KeyCode::BackTab,
                Some(Cmd::Side(true)),
                Some(Cmd::Side(false)),
            ),
            (KeyCode::Enter, Some(Cmd::Side(true)), None),
            (KeyCode::Esc, None, Some(Cmd::Side(false))),
            // The list's tabs; the row's value.
            (KeyCode::Left, Some(Cmd::Tab(-1)), None),
            (KeyCode::Right, Some(Cmd::Tab(1)), None),
            // The overlay's, from either.
            (KeyCode::Char('q'), None, None),
            (KeyCode::Char(']'), None, None),
            (KeyCode::Char('3'), None, None),
            // A setting's own does nothing in the list.
            (KeyCode::Char(' '), Some(Cmd::Nothing), None),
            (KeyCode::Char('i'), Some(Cmd::Nothing), None),
        ] {
            assert_eq!(key_cmd(false, 0, 3, &ev(key)), list, "{key:?} in the list");
            assert_eq!(key_cmd(true, 0, 3, &ev(key)), settings, "{key:?} in a row");
        }
        assert_eq!(key_cmd(false, 0, 0, &ev(KeyCode::Tab)), None, "no projects");
    }

    /// `↑` / `↓` in the list step a project and keep the setting; in the
    /// settings they never leave the project.
    #[test]
    fn the_arrows_stay_in_their_panel() {
        let n = PROJECT_SETTINGS.len();
        let (up, down) = (ev(KeyCode::Up), ev(KeyCode::Down));
        assert_eq!(key_cmd(false, 2, 2, &down), Some(Cmd::Move(n + 2)));
        assert_eq!(key_cmd(false, n + 2, 2, &up), Some(Cmd::Move(2)));
        assert_eq!(key_cmd(false, n + 2, 2, &down), Some(Cmd::Nothing));
        assert_eq!(key_cmd(false, 2, 2, &up), Some(Cmd::Strip));
        assert_eq!(key_cmd(true, n, 2, &up), Some(Cmd::Move(n)));
        assert_eq!(key_cmd(true, n - 1, 2, &down), Some(Cmd::Move(n - 1)));
        assert_eq!(key_cmd(true, 0, 2, &down), Some(Cmd::Move(1)));
    }

    #[test]
    fn a_long_line_is_cut_at_three() {
        let text = "word ".repeat(60);
        let lines = about_lines(&text, 30);
        assert_eq!(lines.len(), ABOUT_LINES);
        assert!(lines[2].ends_with('…'), "{lines:?}");
        assert_eq!(about_lines("one line", 30), ["one line"]);
    }
}
