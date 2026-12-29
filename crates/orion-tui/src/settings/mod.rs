//! SETTINGS (`⌘,`): one window for everything orion can be told, in two
//! panels. On the left the menu, every page of it under a heading
//! ([`pages`]) — an account, a project, an automation and a connection
//! each its own — with a filter over it; on the right the page the menu is
//! on, its rows drawn by [`draw`] and changed by [`act`].
//!
//! The keys are every modal's (`nav`) and mean one thing each: `↑`/`↓` the
//! rows, `Tab` the other panel, `←`/`→` the page's tabs when it has any,
//! Enter changes the row — a switch flips, a choice drops its whole list
//! open under the row, a line is typed where it stands — and Esc goes back
//! a step. No row has a key of its own: what can be done to something is a
//! row on its page. A letter typed goes to the filter, which finds any
//! setting by name, and the page it is on shows beside it as the cursor
//! moves down the results.
//!
//! Where the cursor is lives in [`Place`] on the `App`, so a visit
//! elsewhere (the preset editor, a sign-in) comes back to it, and a visit
//! ended lately is taken up where it was. What is open just now — a list,
//! a line, a question, the filter — is the [`SettingsView`]'s and goes
//! with it.
//!
//! INPUT PARITY, as in REMOTE MACHINES: a click puts the cursor on a row,
//! and a click on the row it is on is Enter; on a search's result, or an
//! option of an open list, one click is both.

mod act;
mod draw;
mod pages;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use crate::app::{App, NoticeLevel, Overlay};
use crate::config::{Choice, Config};
use crate::hints::Hint;
use crate::nav;
use crate::text_input::TextInput;

pub(crate) use act::{land_safari_profiles, show_preset};
pub use draw::draw;
use pages::Row;
pub use pages::{Page, Set};

/// How long the place is remembered once the window has closed: past it,
/// an open starts at the top like the first.
const REMEMBERED_FOR: Duration = Duration::from_secs(60);
/// How many rows `PgUp`/`PgDn` move.
const PAGE_STEP: isize = 10;

pub(crate) mod keys {
    use crate::hints::Key;
    use crate::nav;

    pub const ROWS: Key = nav::ROWS;
    pub const TO_PAGE: Key = nav::PANELS.doing("page");
    pub const TO_MENU: Key = nav::PANELS.doing("menu");
    pub const TABS: Key = nav::SIDEWAYS;
    pub const TABS_ANYWHERE: Key = nav::SIDEWAYS_ANYWHERE;
    /// A heading of the menu at a time.
    pub const JUMP: Key = Key::new(&["cmd+up", "cmd+down"], "section").show(2);
    pub const PAGE: Key = nav::PAGE;
    pub const ENDS: Key = nav::ENDS;
    pub const ENTER: Key = nav::OPEN;
    /// Enter's twin on a page, where no letter is being typed.
    pub const SPACE: Key = Key::new(&["space"], "change");
    pub const CLOSE: Key = nav::CLOSE;
    #[cfg(test)]
    pub const ALL: &[Key] = &[
        ROWS,
        TO_PAGE,
        TO_MENU,
        TABS,
        TABS_ANYWHERE,
        JUMP,
        PAGE,
        ENDS,
        ENTER,
        SPACE,
        CLOSE,
    ];
}

/// The panel with the keys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Side {
    #[default]
    Menu,
    Page,
}

/// Where the cursor is, kept between opens.
#[derive(Debug, Clone, Default)]
pub struct Place {
    page: Page,
    side: Side,
    /// Each page's own tab and row, as it was left.
    spots: HashMap<Page, Spot>,
    closed_at: Option<Instant>,
}

#[derive(Debug, Clone, Default)]
struct Spot {
    tab: usize,
    /// The row the cursor is on, and its index when last there: where the
    /// cursor stays when that row has gone.
    on: Option<Set>,
    at: usize,
}

/// What is open over the row the cursor is on.
#[derive(Debug, Clone)]
enum Open {
    Pick(Pick),
    Type(TextInput),
    Ask(Asked),
}

/// A choice's list.
#[derive(Debug, Clone)]
struct Pick {
    options: Vec<Choice>,
    /// The word of the one in use.
    now: String,
    /// What the list is narrowed by.
    typed: TextInput,
    /// The cursor, an index into [`Pick::shown`].
    at: usize,
}

impl Pick {
    /// One written by hand in config.json is on the list too, or Enter
    /// would lose it.
    fn new(mut options: Vec<Choice>, now: String) -> Self {
        let listed = options.iter().any(|c| c.word.eq_ignore_ascii_case(&now));
        if !listed && !now.is_empty() {
            options.insert(0, Choice::plain(&now));
        }
        let at = position(&options, &now);
        Self {
            options,
            now,
            typed: TextInput::new(),
            at,
        }
    }

    /// The options what was typed leaves.
    fn shown(&self) -> Vec<&Choice> {
        let words = words(self.typed.as_str());
        self.options
            .iter()
            .filter(|c| has(&c.label, &words))
            .collect()
    }

    fn step(&mut self, by: isize) {
        self.at = stepped(self.at, by, self.shown().len());
    }
}

fn position(options: &[Choice], word: &str) -> usize {
    options
        .iter()
        .position(|c| c.word.eq_ignore_ascii_case(word))
        .unwrap_or(0)
}

/// A question under the row, before something that can't be taken back.
#[derive(Debug, Clone)]
struct Asked {
    says: String,
    /// What Enter does.
    verb: &'static str,
}

/// One result of a search: a page, or a row on one.
#[derive(Debug, Clone)]
struct Hit {
    page: Page,
    /// The tab the row is on, and the row; None for the page itself.
    row: Option<(usize, Set)>,
    label: String,
    /// What it is found in: the row's page, the page's heading.
    within: String,
}

/// What a click lands on.
#[derive(Debug, Clone)]
enum Target {
    Filter,
    Page(Page),
    Hit(usize),
    Tab(usize),
    Row(Set),
    Option(usize),
}

#[derive(Debug, Clone, Default)]
pub struct SettingsView {
    query: TextInput,
    hits: Vec<Hit>,
    hit: usize,
    open: Option<Open>,
    /// The row it was opened on. What Enter does is that row's or nothing:
    /// a project or an account can go while its line is being typed.
    opened_on: Option<(Page, Set)>,
    /// A word about the last thing done, over the explanation.
    notice: Option<(String, NoticeLevel)>,
    /// The window's rect, where its clicks land and how far each panel is
    /// scrolled, written back as it draws.
    pub area: Rect,
    targets: Vec<(Rect, Target)>,
    menu_top: usize,
    page_top: usize,
    /// The page and tab `page_top` is of.
    drawn: Option<(Page, usize)>,
}

impl SettingsView {
    pub fn warn(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), NoticeLevel::Warn));
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), NoticeLevel::Info));
    }

    /// The field with the caret, for the mouse and a paste: the line being
    /// typed, a list's filter, else the menu's.
    pub fn field(&mut self) -> Option<&mut TextInput> {
        match &mut self.open {
            Some(Open::Type(input)) => Some(input),
            Some(Open::Pick(pick)) => Some(&mut pick.typed),
            Some(Open::Ask(_)) => None,
            None => Some(&mut self.query),
        }
    }

    /// Whether [`SettingsView::field`] is the menu's filter.
    pub fn filtering(&self) -> bool {
        self.open.is_none()
    }

    fn searching(&self) -> bool {
        !self.query.trim().is_empty()
    }
}

fn view(app: &App) -> Option<&SettingsView> {
    match &app.overlay {
        Some(Overlay::Settings(view)) => Some(view),
        _ => None,
    }
}

fn view_mut(app: &mut App) -> Option<&mut SettingsView> {
    match &mut app.overlay {
        Some(Overlay::Settings(view)) => Some(view),
        _ => None,
    }
}

/// Nothing open any more, nor said about it.
fn shut(app: &mut App) {
    if let Some(view) = view_mut(app) {
        view.open = None;
        view.notice = None;
    }
}

/// Say why nothing was done, on the line under the page.
pub fn warn(app: &mut App, why: impl Into<String>) {
    say(app, Err::<String, _>(why.into()));
}

/// Say `result` on the line under the page: what happened, or why nothing
/// did. Nothing when the window isn't up.
pub fn say(app: &mut App, result: Result<impl Into<String>, String>) {
    if let Some(view) = view_mut(app) {
        match result {
            Ok(note) => view.info(note),
            Err(why) => view.warn(why),
        }
    }
}

/// The page on show and the panel with the keys, when the window is up.
#[cfg(test)]
pub(crate) fn place(app: &App) -> Option<(Page, Side)> {
    view(app)?;
    Some((page(app, &Config::load()), app.settings.side))
}

/// What the line under the page was told to say.
#[cfg(test)]
pub(crate) fn notice(app: &App) -> Option<&str> {
    view(app)?.notice.as_ref().map(|(text, _)| text.as_str())
}

/// Every explanation on every page of a fresh orion.
#[cfg(test)]
pub(crate) fn explanations() -> Vec<String> {
    let (app, cfg) = (App::new(), Config::default());
    let mut all: Vec<String> = crate::config::all_settings()
        .map(crate::config::setting_hint)
        .collect();
    for page in pages::pages(&app, &cfg) {
        for tab in 0..page.tabs().len().max(1) {
            let rows = pages::rows(pages::items(&app, &cfg, &page, tab));
            all.extend(rows.into_iter().map(|row| row.explain));
        }
    }
    all
}

// ---- opening and closing ----

/// The window from the panels: where it was left if that was just now,
/// else at the top of the menu.
pub fn open(app: &mut App) {
    if app
        .settings
        .closed_at
        .is_some_and(|at| at.elapsed() >= REMEMBERED_FOR)
    {
        app.settings = Place::default();
    }
    reopen(app);
}

/// The window up at its [`Place`]: where a visit elsewhere comes back to.
pub fn reopen(app: &mut App) {
    app.overlay = Some(Overlay::Settings(SettingsView::default()));
    app.dirty = true;
    open_only_line(app);
}

/// The window on `page` with the keys on `side`, the cursor on row `on` of
/// it when one is named and where it was otherwise.
pub fn open_at(app: &mut App, page: Page, side: Side, on: Option<Set>) {
    if let Some(on) = on {
        let cfg = Config::load();
        let tab = (0..page.tabs().len().max(1))
            .find(|tab| {
                pages::rows(pages::items(app, &cfg, &page, *tab))
                    .iter()
                    .any(|row| row.set == on)
            })
            .unwrap_or_default();
        app.settings.put(&page, tab, Some(on), 0);
    }
    app.settings.page = page;
    app.settings.side = side;
    reopen(app);
}

/// Take the window down, its place remembered a while ([`open`]).
pub fn close(app: &mut App) {
    app.overlay = None;
    app.settings.closed_at = Some(Instant::now());
}

/// The Claude accounts in the menu, on `id`'s page — the default one's when
/// None. **Claude accounts** in the COMMAND PALETTE.
pub fn open_accounts(app: &mut App, id: Option<&str>) {
    let id = id.unwrap_or(orion_core::AgentKind::Claude.as_str());
    open_at(app, Page::Account(id.into()), Side::Menu, None);
}

/// The connections in the menu. **Connections** in the COMMAND PALETTE.
pub fn open_connections(app: &mut App) {
    open_at(app, Page::Away, Side::Menu, None);
}

/// The page of the agent a session picker's row runs on, on its switch.
pub fn open_agent(app: &mut App, id: &str) {
    let account = Config::load()
        .effective_harness_by_id(id)
        .is_claude_account();
    let page = match account {
        true => Page::Account(id.into()),
        false => Page::Harness(id.into()),
    };
    let on = Set::Field(crate::config::HarnessField::Enabled);
    open_at(app, page, Side::Page, Some(on));
}

// ---- the place ----

impl Place {
    fn spot(&self, page: &Page) -> Spot {
        self.spots.get(page).cloned().unwrap_or_default()
    }

    fn put(&mut self, page: &Page, tab: usize, on: Option<Set>, at: usize) {
        self.spots.insert(page.clone(), Spot { tab, on, at });
    }
}

/// The page on show; one that has gone — a project removed, an account —
/// leaves the first of its section.
fn page(app: &App, cfg: &Config) -> Page {
    let all = pages::pages(app, cfg);
    let page = &app.settings.page;
    if all.contains(page) {
        return page.clone();
    }
    all.into_iter()
        .find(|p| p.section() == page.section())
        .unwrap_or_default()
}

/// `page`'s tab on show.
fn tab(app: &App, page: &Page) -> usize {
    let last = page.tabs().len().saturating_sub(1);
    app.settings.spot(page).tab.min(last)
}

/// The rows of the page and tab on show, and which the cursor is on.
fn rows(app: &App, cfg: &Config) -> (Page, Vec<Row>, usize) {
    let page = page(app, cfg);
    let rows = pages::rows(pages::items(app, cfg, &page, tab(app, &page)));
    let at = cursor(app, &page, &rows);
    (page, rows, at)
}

fn cursor(app: &App, page: &Page, rows: &[Row]) -> usize {
    let spot = app.settings.spot(page);
    rows.iter()
        .position(|row| Some(&row.set) == spot.on.as_ref())
        .unwrap_or(spot.at.min(rows.len().saturating_sub(1)))
}

fn put_cursor(app: &mut App, page: &Page, rows: &[Row], at: usize) {
    let tab = tab(app, page);
    let on = rows.get(at).map(|row| row.set.clone());
    app.settings.put(page, tab, on, at);
}

/// `at` moved `by`, stopping at either end of `len`.
fn stepped(at: usize, by: isize, len: usize) -> usize {
    at.saturating_add_signed(by).min(len.saturating_sub(1))
}

// ---- searching ----

/// What is typed, a word at a time, lowercase.
fn words(typed: &str) -> Vec<String> {
    typed.split_whitespace().map(str::to_lowercase).collect()
}

fn has(text: &str, words: &[String]) -> bool {
    let text = text.to_lowercase();
    words.iter().all(|word| text.contains(word))
}

/// Every page and row whose name holds each word typed — a row's, with its
/// page's and its section's — the pages first. A page found by its own name
/// doesn't list its rows too.
fn search(app: &App, cfg: &Config, typed: &str) -> Vec<Hit> {
    let words = words(typed);
    let mut pages_found = Vec::new();
    let mut rows_found = Vec::new();
    for page in pages::pages(app, cfg) {
        let name = page.name(app, cfg);
        let section = page.section().title();
        let (title, _) = page.heading(app, cfg);
        if has(&format!("{name} {title}"), &words) {
            pages_found.push(Hit {
                page,
                row: None,
                label: name,
                within: section.into(),
            });
            continue;
        }
        for tab in 0..page.tabs().len().max(1) {
            let rows = pages::rows(pages::items(app, cfg, &page, tab));
            rows_found.extend(
                rows.into_iter()
                    .filter(|row| {
                        let text = format!("{} {} {name} {section}", row.label, row.also);
                        has(&text, &words)
                    })
                    .map(|row| Hit {
                        page: page.clone(),
                        row: Some((tab, row.set)),
                        label: row.label,
                        within: name.clone(),
                    }),
            );
        }
    }
    pages_found.extend(rows_found);
    pages_found
}

/// The filter changed: its results again, the first one on show.
fn search_again(app: &mut App) {
    let Some(typed) = view(app).map(|v| v.query.as_str().to_string()) else {
        return;
    };
    let hits = match typed.trim().is_empty() {
        true => Vec::new(),
        false => search(app, &Config::load(), &typed),
    };
    if let Some(view) = view_mut(app) {
        view.hits = hits;
        view.menu_top = 0;
    }
    show_hit(app, 0);
}

/// The cursor on result `at`: its page beside it, on its row.
fn show_hit(app: &mut App, at: usize) {
    let Some(view) = view_mut(app) else {
        return;
    };
    view.hit = at;
    let Some(hit) = view.hits.get(at).cloned() else {
        return;
    };
    if let Some((tab, on)) = hit.row {
        app.settings.put(&hit.page, tab, Some(on), 0);
    }
    app.settings.page = hit.page;
}

fn clear_search(app: &mut App) {
    if let Some(view) = view_mut(app) {
        view.query.clear();
        view.hits.clear();
        view.hit = 0;
        view.menu_top = 0;
    }
}

// ---- moving ----

fn go(app: &mut App, page: Page) {
    app.settings.page = page;
}

/// Into the page from the menu: the row a search found lit, the search
/// done with. A search that found nothing leads nowhere.
fn enter_page(app: &mut App) {
    if view(app).is_some_and(|v| v.searching() && v.hits.is_empty()) {
        return;
    }
    clear_search(app);
    app.settings.side = Side::Page;
    open_only_line(app);
}

/// **Add account** has one line to fill, so it is open whenever that page
/// has the keys.
fn open_only_line(app: &mut App) {
    let shut = view(app).is_some_and(|v| v.open.is_none());
    if shut && app.settings.side == Side::Page && page(app, &Config::load()) == Page::AddAccount {
        act::enter(app);
    }
}

fn step_menu(app: &mut App, by: isize) {
    if let Some((at, n)) = view(app)
        .filter(|v| v.searching())
        .map(|v| (v.hit, v.hits.len()))
    {
        return show_hit(app, stepped(at, by, n));
    }
    let cfg = Config::load();
    let all = pages::pages(app, &cfg);
    let now = page(app, &cfg);
    let at = all.iter().position(|p| *p == now).unwrap_or(0);
    go(app, all[stepped(at, by, all.len())].clone());
}

fn step_rows(app: &mut App, by: isize) {
    let cfg = Config::load();
    let (page, rows, at) = rows(app, &cfg);
    put_cursor(app, &page, &rows, stepped(at, by, rows.len()));
}

fn step(app: &mut App, by: isize) {
    match app.settings.side {
        Side::Menu => step_menu(app, by),
        Side::Page => step_rows(app, by),
    }
}

/// A heading up or down the menu.
fn jump(app: &mut App, down: bool) {
    let cfg = Config::load();
    let all = pages::pages(app, &cfg);
    let sections: Vec<_> = all.iter().map(Page::section).collect();
    let now = page(app, &cfg);
    let at = all.iter().position(|p| *p == now).unwrap_or(0);
    if let Some(to) = crate::ui::section_jump(&sections, at, down) {
        go(app, all[to].clone());
    }
}

fn show_tab(app: &mut App, page: &Page, to: usize) {
    app.settings.put(page, to, None, 0);
}

fn step_tabs(app: &mut App, by: i32) {
    let page = page(app, &Config::load());
    let tabs: Vec<usize> = (0..page.tabs().len()).collect();
    if !tabs.is_empty() {
        let to = nav::cycle(&tabs, tab(app, &page), by > 0);
        show_tab(app, &page, to);
    }
}

/// The keys to the menu, its filter with them.
pub fn to_menu(app: &mut App) {
    app.settings.side = Side::Menu;
}

fn back(app: &mut App) {
    match app.settings.side {
        Side::Page => app.settings.side = Side::Menu,
        Side::Menu if view(app).is_some_and(|v| !v.query.is_empty()) => clear_search(app),
        Side::Menu => close(app),
    }
}

/// How far a key that walks a list moves.
fn walk(key: &KeyEvent) -> Option<isize> {
    if let Some(by) = nav::row(key) {
        return Some(by as isize);
    }
    match key.code {
        KeyCode::PageUp if keys::PAGE.matches(key) => Some(-PAGE_STEP),
        KeyCode::PageDown if keys::PAGE.matches(key) => Some(PAGE_STEP),
        KeyCode::Home if keys::ENDS.matches(key) => Some(isize::MIN),
        KeyCode::End if keys::ENDS.matches(key) => Some(isize::MAX),
        _ => None,
    }
}

pub fn handle_key(app: &mut App, key: KeyEvent) {
    app.dirty = true;
    let Some(view) = view_mut(app) else {
        return;
    };
    let searching = view.searching();
    if view.open.is_some() {
        return open_key(app, key);
    }
    view.notice = None;
    let menu = app.settings.side == Side::Menu;
    let sideways = match menu {
        true => nav::side_anywhere(&key),
        false => nav::side(&key).or(nav::side_anywhere(&key)),
    };
    if nav::closes(&key) {
        back(app);
    } else if nav::panel(&key).is_some() || (menu && keys::ENTER.matches(&key)) {
        match menu {
            true => enter_page(app),
            false => app.settings.side = Side::Menu,
        }
    } else if keys::ENTER.matches(&key) || (!menu && keys::SPACE.matches(&key)) {
        act::enter(app);
    } else if let Some(by) = walk(&key) {
        step(app, by);
    } else if keys::JUMP.matches(&key) {
        if !searching {
            jump(app, key.code == KeyCode::Down);
        }
    } else if let Some(by) = sideways {
        if !searching {
            step_tabs(app, by);
        }
    } else if menu || nav::types(&key) {
        app.settings.side = Side::Menu;
        if type_filter(app, &key) {
            search_again(app);
        }
    }
}

/// `key` into the menu's filter; true when that changed it. A space first
/// would find nothing.
fn type_filter(app: &mut App, key: &KeyEvent) -> bool {
    view_mut(app).is_some_and(|view| {
        let blank = view.query.is_empty() && keys::SPACE.matches(key);
        !blank && view.query.handle_key(key).changed()
    })
}

/// A paste goes where the caret is.
pub fn paste(app: &mut App, text: &str) -> bool {
    let menu = app.settings.side == Side::Menu;
    let Some(view) = view_mut(app) else {
        return false;
    };
    let filter = view.filtering();
    match view.field() {
        Some(input) if menu || !filter => input.insert_str(text),
        _ => return false,
    }
    match filter {
        true => search_again(app),
        false => narrowed(app),
    }
    true
}

/// What a list is narrowed by changed: the cursor on the first option left.
fn narrowed(app: &mut App) {
    if let Some(Open::Pick(pick)) = view_mut(app).and_then(|v| v.open.as_mut()) {
        pick.at = match pick.typed.is_empty() {
            true => position(&pick.options, &pick.now),
            false => 0,
        };
    }
}

/// A key while a list, a line or a question is open.
fn open_key(app: &mut App, key: KeyEvent) {
    let Some(open) = view_mut(app).and_then(|v| v.open.as_mut()) else {
        return;
    };
    let enter = keys::ENTER.matches(&key);
    match open {
        _ if nav::closes(&key) => match open {
            Open::Pick(pick) if !pick.typed.is_empty() => {
                pick.typed.clear();
                narrowed(app);
            }
            _ => leave_open(app),
        },
        Open::Pick(pick) => {
            let blank = pick.typed.is_empty() && keys::SPACE.matches(&key);
            if enter || blank {
                act::choose(app);
            } else if let Some(by) = walk(&key) {
                pick.step(by);
                act::moved_through_list(app);
            } else if pick.typed.handle_key(&key).changed() {
                narrowed(app);
            }
        }
        Open::Type(_) if enter => act::submit(app),
        Open::Type(input) => {
            if input.handle_key(&key).changed() {
                // Why the last Enter was refused goes with the fix.
                if let Some(view) = view_mut(app) {
                    view.notice = None;
                }
            }
        }
        Open::Ask(_) if enter => act::confirm(app),
        Open::Ask(_) => {}
    }
}

/// Close what is open, nothing changed.
fn leave_open(app: &mut App) {
    shut(app);
    // There is nothing else on the page to be on.
    if page(app, &Config::load()) == Page::AddAccount {
        app.settings.side = Side::Menu;
    }
}

pub fn handle_mouse(app: &mut App, mouse: MouseEvent, at: Position) {
    match mouse.kind {
        MouseEventKind::ScrollUp => wheel(app, -1),
        MouseEventKind::ScrollDown => wheel(app, 1),
        MouseEventKind::Down(MouseButton::Left) => {
            let hit = view(app).and_then(|v| {
                let mut from_the_top = v.targets.iter().rev();
                from_the_top.find(|(rect, _)| rect.contains(at))
            });
            if let Some(target) = hit.map(|(_, target)| target.clone()) {
                click(app, target);
            }
        }
        // A pointer passing over changes nothing to draw.
        _ => return,
    }
    app.dirty = true;
}

/// The wheel walks what has the keys, as `↑`/`↓` would.
fn wheel(app: &mut App, by: isize) {
    let Some(view) = view_mut(app) else {
        return;
    };
    match &mut view.open {
        Some(Open::Pick(pick)) => {
            pick.step(by);
            act::moved_through_list(app);
        }
        Some(_) => {}
        None => {
            view.notice = None;
            step(app, by);
        }
    }
}

fn click(app: &mut App, target: Target) {
    let cfg = Config::load();
    if let Target::Option(at) = target {
        if let Some(Open::Pick(pick)) = view_mut(app).and_then(|v| v.open.as_mut()) {
            pick.at = at;
            act::choose(app);
        }
        return;
    }
    let menu = app.settings.side == Side::Menu;
    if let (Target::Row(set), Some(view)) = (&target, view(app)) {
        let its_own = view.opened_on.as_ref().is_some_and(|(_, on)| on == set);
        match &view.open {
            // The line being typed there stays as it is.
            Some(Open::Type(_)) if its_own => return,
            Some(_) if its_own => return leave_open(app),
            _ => {}
        }
    }
    shut(app);
    match target {
        Target::Filter => app.settings.side = Side::Menu,
        Target::Page(to) => {
            let again = menu && page(app, &cfg) == to;
            app.settings.side = Side::Menu;
            go(app, to);
            if again {
                enter_page(app);
            }
        }
        Target::Hit(at) => {
            show_hit(app, at);
            enter_page(app);
        }
        Target::Tab(to) => {
            let page = page(app, &cfg);
            clear_search(app);
            app.settings.side = Side::Page;
            show_tab(app, &page, to);
        }
        Target::Row(set) => {
            clear_search(app);
            app.settings.side = Side::Page;
            let (page, rows, was) = rows(app, &cfg);
            let Some(at) = rows.iter().position(|row| row.set == set) else {
                return;
            };
            put_cursor(app, &page, &rows, at);
            if !menu && was == at {
                act::enter(app);
            }
            open_only_line(app);
        }
        Target::Option(_) => {}
    }
}

/// The keys on the window's bottom border, for what the cursor is on.
fn hints(app: &App, view: &SettingsView, page: &Page, row: Option<&Row>) -> Vec<Hint> {
    let cancel = keys::CLOSE.hint_as("cancel");
    match &view.open {
        Some(Open::Pick(pick)) => {
            let esc = match pick.typed.is_empty() {
                true => cancel,
                false => keys::CLOSE.hint_as("clear"),
            };
            return vec![
                keys::ROWS.hint_as("pick"),
                keys::ENTER.hint_as("choose").kept(),
                esc.kept(),
            ];
        }
        Some(Open::Type(_)) => {
            let does = match row.map(|row| &row.set) {
                Some(Set::Email | Set::SignedIn) => "sign in",
                _ => "save",
            };
            return vec![keys::ENTER.hint_as(does).kept(), cancel.kept()];
        }
        Some(Open::Ask(asked)) => {
            return vec![
                keys::ENTER.hint_as(asked.verb).kept(),
                keys::CLOSE.hint_as("keep it").kept(),
            ]
        }
        None => {}
    }
    let tabs = !page.tabs().is_empty() && !view.searching();
    let mut hints = Vec::new();
    if app.settings.side == Side::Menu {
        hints.extend([keys::ENTER.hint().kept(), keys::ROWS.hint()]);
        if view.searching() {
            hints.push(keys::CLOSE.hint_as("clear").kept());
            return hints;
        }
        hints.push(keys::TO_PAGE.hint());
        if tabs {
            hints.push(keys::TABS_ANYWHERE.hint());
        }
        hints.push(keys::CLOSE.hint().kept());
        return hints;
    }
    if let Some(verb) = row.map(|row| row.verb).filter(|verb| !verb.is_empty()) {
        hints.push(keys::ENTER.hint_as(verb).kept());
    }
    hints.push(keys::ROWS.hint());
    if tabs {
        hints.push(keys::TABS.hint());
    }
    hints.extend([keys::TO_MENU.hint(), keys::CLOSE.hint_as("back").kept()]);
    hints
}
