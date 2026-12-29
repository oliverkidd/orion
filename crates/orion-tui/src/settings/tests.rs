//! SETTINGS driven as the user drives it: keys and clicks in, the screen
//! and config.json out.

use std::path::Path;

use crossterm::event::KeyModifiers;
use orion_core::ProjectId;

use super::*;
use crate::automations::{Automation, SettingRow};
use crate::claude_accounts;
use crate::config::{Connection, HarnessField, SettingKind};
use crate::event_loop::tests::{
    click, draw_to_string, many_projects, on_the_second_account, seed_tree, type_text,
    with_config_json, with_default_config, with_seeded_presets, with_two_accounts,
};
use pages::{Missing, Value};

const NONE: KeyModifiers = KeyModifiers::NONE;

fn key(app: &mut App, code: KeyCode) {
    key_with(app, code, NONE);
}

fn key_with(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
    crate::event_loop::tests::press(app, code, modifiers, &mut Vec::new());
}

fn typed(app: &mut App, text: &str) {
    type_text(app, text, &mut Vec::new());
}

/// Empty the line being typed, then type `text` and Enter.
fn write(app: &mut App, text: &str) {
    view_mut(app).unwrap().field().unwrap().clear();
    typed(app, text);
    key(app, KeyCode::Enter);
}

fn screen(app: &mut App) -> String {
    draw_to_string(app, 120, 40)
}

fn has_all(screen: &str, needles: &[&str]) {
    for needle in needles {
        assert!(screen.contains(needle), "{needle}:\n{screen}");
    }
}

/// The window on `set`'s row of `page`.
fn on(app: &mut App, page: Page, set: Set) {
    open_at(app, page, Side::Page, Some(set));
}

/// The row the cursor is on.
fn row(app: &App) -> Set {
    let (_, rows, at) = rows(app, &Config::load());
    rows[at].set.clone()
}

/// The open list: its options and which the cursor is on.
fn list(app: &App) -> (Vec<String>, usize) {
    match &view(app).unwrap().open {
        Some(Open::Pick(pick)) => {
            let shown = pick.shown().into_iter().map(|c| c.label.clone());
            (shown.collect(), pick.at)
        }
        other => panic!("no list: {other:?}"),
    }
}

/// The line being typed, as it stands.
fn line(app: &App) -> Option<&str> {
    match &view(app)?.open {
        Some(Open::Type(input)) => Some(input.as_str()),
        _ => None,
    }
}

fn asked(app: &App) -> Option<&str> {
    match &view(app)?.open {
        Some(Open::Ask(asked)) => Some(asked.says.as_str()),
        _ => None,
    }
}

fn account(id: &str) -> Page {
    Page::Account(id.into())
}

fn demo() -> Page {
    Page::Project(ProjectId("p1".into()))
}

/// Click what the last draw put on screen for the first target `is` takes.
fn click_on(app: &mut App, is: impl Fn(&Target) -> bool) {
    screen(app);
    let targets = &view(app).unwrap().targets;
    let (rect, _) = targets.iter().find(|(_, t)| is(t)).expect("on screen");
    let (x, y) = (rect.x + 1, rect.y);
    click(app, x, y, &mut Vec::new());
}

// ---- getting about ----

/// It opens on the menu; Enter and Tab go into the page, and Esc comes
/// back a step at a time and then out.
#[test]
fn enter_goes_in_and_esc_steps_back_out() {
    with_default_config(|| {
        let mut app = App::new();
        key(&mut app, KeyCode::Char('s'));
        assert_eq!(place(&app), Some((Page::General, Side::Menu)));
        key(&mut app, KeyCode::Enter);
        assert_eq!(place(&app), Some((Page::General, Side::Page)));
        key(&mut app, KeyCode::Tab);
        assert_eq!(place(&app), Some((Page::General, Side::Menu)));
        key(&mut app, KeyCode::Tab);
        // Something open on a row is a step of its own.
        key(&mut app, KeyCode::Enter);
        assert!(!list(&app).0.is_empty());
        key(&mut app, KeyCode::Esc);
        assert_eq!(place(&app), Some((Page::General, Side::Page)));
        key(&mut app, KeyCode::Esc);
        assert_eq!(place(&app), Some((Page::General, Side::Menu)));
        key(&mut app, KeyCode::Esc);
        assert!(app.overlay.is_none());
    });
}

/// `↑`/`↓` walk the pages and stop at either end; `⌘↑`/`⌘↓` a heading at a
/// time.
#[test]
fn the_arrows_walk_the_menu_and_stop_at_its_ends() {
    with_default_config(|| {
        let mut app = App::new();
        seed_tree(&mut app);
        open(&mut app);
        key(&mut app, KeyCode::Up);
        assert_eq!(place(&app).unwrap().0, Page::General);
        key(&mut app, KeyCode::Down);
        assert_eq!(place(&app).unwrap().0, Page::Presets);
        for section in ["Accounts", "Projects", "Factory", "Connections"] {
            key_with(&mut app, KeyCode::Down, KeyModifiers::SUPER);
            assert_eq!(place(&app).unwrap().0.section().title(), section);
        }
        key(&mut app, KeyCode::End);
        assert_eq!(place(&app).unwrap().0, Page::GithubLinear);
        key(&mut app, KeyCode::Down);
        assert_eq!(place(&app).unwrap().0, Page::GithubLinear);
    });
}

/// On a page the rows stop at either end too, and each page keeps its own
/// row.
#[test]
fn each_page_keeps_the_row_it_was_left_on() {
    with_default_config(|| {
        let mut app = App::new();
        open(&mut app);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Up);
        assert_eq!(row(&app), Set::Kind(SettingKind::QuickPromptKind));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        let left = row(&app);
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::End);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Enter);
        assert_eq!(row(&app), left);
    });
}

/// Closed and opened again within a minute, it is where it was left; later
/// than that it starts at the top.
#[test]
fn the_place_is_remembered_for_a_minute() {
    with_default_config(|| {
        let mut app = App::new();
        on(
            &mut app,
            Page::Away,
            Set::Kind(crate::config::AWAY_SETTINGS[1].kind),
        );
        close(&mut app);
        open(&mut app);
        assert_eq!(place(&app), Some((Page::Away, Side::Page)));
        assert_eq!(row(&app), Set::Kind(crate::config::AWAY_SETTINGS[1].kind));
        // A click outside is a close like any other.
        screen(&mut app);
        click(&mut app, 0, 0, &mut Vec::new());
        assert!(app.overlay.is_none());
        assert!(app.settings.closed_at.is_some());
        app.settings.closed_at = Instant::now().checked_sub(REMEMBERED_FOR);
        open(&mut app);
        assert_eq!(place(&app), Some((Page::General, Side::Menu)));
        assert_eq!(app.settings.spots.len(), 0);
    });
}

/// `←`/`→` walk a page's tabs and nothing else: no row changes under them.
#[test]
fn sideways_is_the_tabs_and_never_a_value() {
    with_default_config(|| {
        let mut app = App::new();
        for spec in crate::config::GENERAL_SETTINGS {
            on(&mut app, Page::General, Set::Kind(spec.kind));
            key(&mut app, KeyCode::Right);
            key(&mut app, KeyCode::Left);
            key(&mut app, KeyCode::Left);
        }
        assert_eq!(
            serde_json::to_value(Config::load()).unwrap(),
            serde_json::to_value(Config::default()).unwrap()
        );

        open_at(&mut app, Page::Shortcuts, Side::Page, None);
        let tabs = Page::Shortcuts.tabs();
        let last = tabs.len() - 1;
        key(&mut app, KeyCode::Right);
        assert_eq!(tab(&app, &Page::Shortcuts), 1);
        key(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Left);
        assert_eq!(tab(&app, &Page::Shortcuts), last, "round");
        // From the menu with shift, where the bare ones are the filter's.
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Right);
        assert_eq!(tab(&app, &Page::Shortcuts), last);
        key_with(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(tab(&app, &Page::Shortcuts), 0);
    });
}

// ---- finding ----

/// What is typed finds a setting wherever it is, its page beside it as the
/// cursor moves; Enter goes to the row, the filter done with.
#[test]
fn the_filter_finds_a_setting_and_enter_goes_to_it() {
    with_default_config(|| {
        let mut app = App::new();
        seed_tree(&mut app);
        open(&mut app);
        typed(&mut app, "quiet");
        assert_eq!(place(&app), Some((Page::Away, Side::Menu)));
        let text = screen(&mut app);
        has_all(&text, &["Quiet hours", "Away and phone", "22:00 to 07:00"]);
        assert!(!text.contains("Connections"), "{text}");
        key(&mut app, KeyCode::Enter);
        assert_eq!(place(&app), Some((Page::Away, Side::Page)));
        let quiet = Set::Kind(SettingKind::Away(crate::config::AwayField::Quiet));
        assert_eq!(row(&app), quiet);
        assert!(view(&app).unwrap().query.is_empty());

        // Words in any order, and more than the label says: its page.
        key(&mut app, KeyCode::Esc);
        typed(&mut app, "branch demo");
        assert_eq!(place(&app).unwrap().0, demo());
        // Esc clears before it closes, and nothing found is said.
        key(&mut app, KeyCode::Esc);
        assert!(view(&app).unwrap().query.is_empty());
        typed(&mut app, "zzz");
        assert!(screen(&mut app).contains("Nothing by that name"));
        key(&mut app, KeyCode::Esc);
        assert!(app.overlay.is_some());
        key(&mut app, KeyCode::Esc);
        assert!(app.overlay.is_none());
    });
}

/// A page found by its name is the page, not every row on it as well.
#[test]
fn a_page_found_by_name_is_listed_once() {
    with_default_config(|| {
        let mut app = App::new();
        open(&mut app);
        typed(&mut app, "slack");
        let hits = &view(&app).unwrap().hits;
        let slack: Vec<_> = hits.iter().filter(|h| h.page == Page::Slack).collect();
        assert_eq!(slack.len(), 1);
        assert!(slack[0].row.is_none());
    });
}

/// No letter does anything to a row: on a page it starts a search.
#[test]
fn a_letter_on_a_page_goes_to_the_filter() {
    with_two_accounts(|_| {
        let mut app = App::new();
        for letter in "rbcgioqsRhjkl19".chars() {
            on(&mut app, account("claude-2"), Set::Nickname);
            key(&mut app, KeyCode::Char(letter));
            assert_eq!(app.settings.side, Side::Menu, "{letter}");
            assert_eq!(view(&app).unwrap().query.as_str(), letter.to_string());
            assert!(view(&app).unwrap().open.is_none());
        }
        on(&mut app, account("claude-2"), Set::Nickname);
        key(&mut app, KeyCode::Backspace);
        assert_eq!(Config::load().claude_accounts.len(), 1);
        assert!(asked(&app).is_none());
    });
}

// ---- changing a row ----

/// Enter and Space flip a switch, saved as it is flipped.
#[test]
fn enter_and_space_flip_a_switch() {
    with_default_config(|| {
        let mut app = App::new();
        on(&mut app, Page::General, Set::Kind(SettingKind::Animations));
        assert!(screen(&mut app).contains("● on"));
        key(&mut app, KeyCode::Enter);
        assert!(!Config::load().animations);
        assert!(!app.animations, "the app follows");
        key(&mut app, KeyCode::Char(' '));
        assert!(Config::load().animations);
        assert_eq!(place(&app), Some((Page::General, Side::Page)));
    });
}

/// Enter on a choice opens every option under the row, the one in use
/// ticked and under the cursor; letters narrow it, Enter takes one and Esc
/// none.
#[test]
fn a_choice_opens_its_whole_list() {
    with_default_config(|| {
        let mut app = App::new();
        on(&mut app, Page::General, Set::Kind(SettingKind::Theme));
        key(&mut app, KeyCode::Enter);
        let (options, was) = list(&app);
        assert_eq!(options, crate::theme::THEMES);
        assert_eq!(options[was], "default");
        assert!(screen(&mut app).contains("default ✓"));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Esc);
        assert_eq!(Config::load().theme, "default");

        key(&mut app, KeyCode::Enter);
        typed(&mut app, "oce");
        assert_eq!(list(&app).0, ["ocean"]);
        key(&mut app, KeyCode::Esc);
        assert_eq!(list(&app), (options, was), "Esc widens it first");
        typed(&mut app, "oce");
        key(&mut app, KeyCode::Enter);
        assert_eq!(Config::load().theme, "ocean");
        assert_eq!(app.theme, Config::load().theme(), "at once");
    });
}

/// What config.json holds that no list offers is on the list all the same.
#[test]
fn a_value_written_by_hand_is_on_its_list() {
    with_config_json(r#"{"dictation_mic": "Studio Microphone"}"#, || {
        let mut app = App::new();
        on(
            &mut app,
            Page::General,
            Set::Kind(SettingKind::DictationMic),
        );
        key(&mut app, KeyCode::Enter);
        assert_eq!(list(&app).0[list(&app).1], "Studio Microphone");
        key(&mut app, KeyCode::Enter);
        assert_eq!(Config::load().dictation_mic, "Studio Microphone");
    });
}

/// A sound plays as the cursor comes to it.
#[test]
fn walking_the_sounds_plays_them() {
    with_default_config(|| {
        let mut app = App::new();
        on(&mut app, Page::General, Set::Kind(SettingKind::DoneSound));
        key(&mut app, KeyCode::Enter);
        app.pending_sound_preview = None;
        key(&mut app, KeyCode::Down);
        assert!(app.pending_sound_preview.is_some());
        key(&mut app, KeyCode::Esc);
        assert_eq!(Config::load().done_sound, "Glass");
    });
}

/// A project's **Base branch** is typed where it stands, into that
/// project's own entry; Esc keeps what it was, and empty is the default
/// again, the entry gone.
#[test]
fn a_line_is_typed_in_its_row() {
    with_default_config(|| {
        let base = |repo: &str| Config::load().project(Path::new(repo)).base_branch;
        let mut app = many_projects(1);
        let branch = Set::Kind(SettingKind::BaseBranch);
        on(&mut app, demo(), branch.clone());
        key(&mut app, KeyCode::Enter);
        assert_eq!(line(&app), Some(""), "what is kept, not what it reads as");
        write(&mut app, "release");
        assert_eq!(base("/tmp/demo"), "release");
        assert_eq!(base("/tmp/extra-1"), "");
        assert!(screen(&mut app).contains("release"));

        key(&mut app, KeyCode::Enter);
        assert_eq!(line(&app), Some("release"));
        typed(&mut app, "-typo");
        key(&mut app, KeyCode::Esc);
        assert_eq!(base("/tmp/demo"), "release");
        assert_eq!(
            (place(&app), row(&app)),
            (Some((demo(), Side::Page)), branch)
        );

        key(&mut app, KeyCode::Enter);
        write(&mut app, "");
        assert!(Config::load().projects.is_empty());
    });
}

/// A line that is refused stays as typed, with why.
#[test]
fn a_refused_line_stays_and_says_why() {
    with_default_config(|| {
        let mut app = App::new();
        let quiet = SettingKind::Away(crate::config::AwayField::Quiet);
        on(&mut app, Page::Away, Set::Kind(quiet));
        key(&mut app, KeyCode::Enter);
        write(&mut app, "late");
        assert_eq!(line(&app), Some("late"));
        assert!(notice(&app).is_some());
        typed(&mut app, "r");
        assert!(notice(&app).is_none(), "gone with the fix under way");
        write(&mut app, "23:00-6:30");
        assert_eq!(Config::load().value_label(quiet), "23:00 to 06:30");
    });
}

/// The last agent on can't be switched off.
#[test]
fn the_last_agent_stays_on() {
    with_default_config(|| {
        let mut app = App::new();
        let agents = ["claude", "codex", "cursor", "grok", "opencode"];
        for id in agents {
            open_agent(&mut app, id);
            assert_eq!(row(&app), Set::Field(HarnessField::Enabled));
            key(&mut app, KeyCode::Enter);
        }
        assert_eq!(
            Config::load().enabled_kinds(),
            [orion_core::AgentKind::OpenCode]
        );
        assert_eq!(notice(&app), Some("keep at least one agent enabled"));
    });
}

/// **Reset all settings** asks under its row: Esc keeps them, Enter
/// doesn't.
#[test]
fn reset_asks_in_place() {
    with_config_json(r#"{"theme": "ocean"}"#, || {
        let mut app = App::new();
        on(&mut app, Page::General, Set::ResetAll);
        key(&mut app, KeyCode::Enter);
        assert!(asked(&app).unwrap().contains("can't be undone"));
        has_all(
            &screen(&mut app),
            &["Put every setting back", "Enter reset", "Esc keep it"],
        );
        key(&mut app, KeyCode::Esc);
        assert_eq!(Config::load().theme, "ocean");
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        assert_eq!(Config::load().theme, "default");
        assert_eq!(place(&app), Some((Page::General, Side::Page)));
    });
}

// ---- accounts ----

/// An account's page: who it is, what it opens and starts with, its badge
/// and its folder, with the email it shares with another flagged.
#[test]
fn an_accounts_page_says_all_of_it() {
    with_two_accounts(|root| {
        std::fs::write(
            root.join(".claude-2/.claude.json"),
            r#"{"oauthAccount": {"emailAddress": "a@b.co"}, "x": 1}"#,
        )
        .unwrap();
        crate::claude_accounts::refresh_now();
        let mut app = App::new();
        open_accounts(&mut app, None);
        assert_eq!(place(&app), Some((account("claude"), Side::Menu)));
        has_all(
            &screen(&mut app),
            &[
                "Accounts",
                "+ Add account",
                "Signed in as",
                "a@b.co",
                "are signed in as one account",
                "Nickname",
                "not set",
                "Links open in",
                "Default browser ▾",
                "New agents",
                "Model",
                "Badge",
                "blue ▾",
                "~/.claude",
                "Sign out",
            ],
        );
    });
}

/// **Signed in as** asks for the email, ready with the one it has, then
/// runs Claude Code's own `claude auth login` for its folder.
#[test]
fn signing_in_asks_for_the_email() {
    with_two_accounts(|root| {
        let mut app = App::new();
        on(&mut app, account("claude-2"), Set::SignedIn);
        key(&mut app, KeyCode::Enter);
        assert_eq!(line(&app), Some(""));
        key(&mut app, KeyCode::Esc);
        assert!(claude_accounts::take_ran().is_empty());
        key(&mut app, KeyCode::Enter);
        write(&mut app, "c@d.co");
        let ran = claude_accounts::take_ran();
        assert_eq!(ran.len(), 1);
        assert_eq!(ran[0].args, ["auth", "login", "--email", "c@d.co"]);
        let dir = root.join(".claude-2").display().to_string();
        assert_eq!(ran[0].env[0], ("CLAUDE_CONFIG_DIR".to_string(), dir));
        assert_eq!(place(&app), Some((account("claude-2"), Side::Page)));

        on(&mut app, account("claude"), Set::SignedIn);
        key(&mut app, KeyCode::Enter);
        assert_eq!(line(&app), Some("a@b.co"));
    });
}

/// **Add account** is one line, open as soon as its page has the keys: an
/// email makes the account, lands on its page and signs it in; one already
/// here goes to its account, no email is refused, and nothing typed leaves
/// it to the browser.
#[test]
fn add_account_takes_an_email_and_signs_it_in() {
    with_two_accounts(|root| {
        std::fs::write(root.join(".claude/CLAUDE.md"), "be terse").unwrap();
        let mut app = App::new();
        let add = |app: &mut App, email: &str| {
            open_at(app, Page::AddAccount, Side::Menu, None);
            key(app, KeyCode::Enter);
            assert_eq!(line(app), Some(""));
            write(app, email);
        };
        add(&mut app, "me@corp.co");
        let ran = claude_accounts::take_ran();
        assert_eq!(ran.len(), 1);
        assert_eq!(ran[0].args, ["auth", "login", "--email", "me@corp.co"]);
        let new = Config::load().claude_accounts[1].id.clone();
        assert_eq!(new, "claude-me-corp-co");
        assert!(root.join(".claude-me-corp-co/CLAUDE.md").is_symlink());
        assert_eq!(place(&app), Some((account(&new), Side::Page)));
        assert!(notice(&app).unwrap().contains("added me@corp.co"));
        // That sign-in was closed: Enter has the email ready.
        key(&mut app, KeyCode::Enter);
        assert_eq!(line(&app), Some("me@corp.co"));

        add(&mut app, "work");
        assert!(notice(&app).unwrap().contains("`work` is no email"));
        assert_eq!(line(&app), Some("work"));
        add(&mut app, "a@b.co");
        assert_eq!(place(&app), Some((account("claude"), Side::Page)));
        assert!(notice(&app).unwrap().contains("already signed in"));
        assert_eq!(Config::load().claude_accounts.len(), 2);
        assert!(claude_accounts::take_ran().is_empty());
        add(&mut app, "");
        assert_eq!(Config::load().claude_accounts.len(), 3);
        assert_eq!(claude_accounts::take_ran()[0].args, ["auth", "login"]);

        // Its line is open however the page came by the keys; Esc leaves.
        open_at(&mut app, Page::AddAccount, Side::Page, None);
        assert_eq!(line(&app), Some(""));
        key(&mut app, KeyCode::Esc);
        assert_eq!(place(&app), Some((Page::AddAccount, Side::Menu)));
    });
}

/// A nickname is what the menu says in place of the email; the id and the
/// folder stay, and an empty one gives the email back.
#[test]
fn a_nickname_is_what_the_menu_says() {
    with_two_accounts(|root| {
        let mut app = App::new();
        on(&mut app, account("claude"), Set::Nickname);
        key(&mut app, KeyCode::Enter);
        write(&mut app, "Personal");
        let label = || {
            let entry = Config::load().effective_harness_by_id("claude");
            entry.display_label().to_string()
        };
        assert_eq!(label(), "a@b.co (Personal)");
        assert_eq!(account("claude").name(&app, &Config::load()), "Personal");
        assert!(screen(&mut app).contains("a@b.co  Personal"));
        key(&mut app, KeyCode::Enter);
        assert_eq!(line(&app), Some("Personal"));
        write(&mut app, "");
        assert_eq!(label(), "a@b.co");

        on(&mut app, account("claude-2"), Set::Nickname);
        key(&mut app, KeyCode::Enter);
        write(&mut app, "Work");
        let cfg = Config::load();
        assert_eq!(cfg.claude_accounts[0].id, "claude-2");
        assert_eq!(cfg.claude_accounts[0].dir(), root.join(".claude-2"));
        assert_eq!(cfg.harnesses["claude-2"].label.as_deref(), Some("Work"));
    });
}

/// The badge's letter and colour, each on it at once.
#[test]
fn the_badge_takes_a_letter_and_a_colour() {
    with_two_accounts(|_| {
        let mut app = App::new();
        let tag = || claude_accounts::tag_of("claude-2").expect("a badge");
        assert_eq!((tag().mark.as_str(), tag().tint), ("C", 1));
        on(&mut app, account("claude-2"), Set::Colour);
        key(&mut app, KeyCode::Enter);
        assert_eq!(list(&app).0, crate::theme::ACCOUNT_TINT_NAMES);
        typed(&mut app, "sage");
        key(&mut app, KeyCode::Enter);
        assert_eq!(tag().tint, 5);
        on(&mut app, account("claude-2"), Set::Letter);
        key(&mut app, KeyCode::Enter);
        assert_eq!(line(&app), Some(""), "orion's letter isn't one of yours");
        write(&mut app, "★");
        assert_eq!(tag().mark, "★");
        assert!(screen(&mut app).contains(" ★ "));
        key(&mut app, KeyCode::Enter);
        write(&mut app, "");
        assert_eq!((tag().mark.as_str(), tag().tint), ("C", 5));
    });
}

/// **Links open in** lists this Mac's browsers and their profiles, Safari's
/// as soon as it answers, the cursor staying on what it was on.
#[test]
fn links_open_in_the_browser_picked() {
    use crate::safari_profile::Listed;
    with_two_accounts(|root| {
        crate::open_url::with_installed(&["Chrome"], || {
            crate::browser_profiles::write_chrome(
                root,
                &[("Default", "Home"), ("Profile 1", "Work")],
            );
            let stored = || crate::open_url::name(Config::load().link_browser("claude-2"));
            let mut app = App::new();
            on(&mut app, account("claude-2"), Set::Links);
            key(&mut app, KeyCode::Enter);
            let before = [
                "Default browser",
                "Safari",
                "Chrome",
                "Chrome · Home",
                "Chrome · Work",
                "Type a browser and profile…",
            ];
            assert_eq!(list(&app), (before.map(String::from).to_vec(), 0));
            key(&mut app, KeyCode::Down);
            key(&mut app, KeyCode::Down);
            let names = ["Home (Test)", "Work"].map(String::from).to_vec();
            land_safari_profiles(&mut app, "claude", Listed::Names(names.clone()));
            assert_eq!(list(&app).0.len(), 6, "another account's list");
            land_safari_profiles(&mut app, "claude-2", Listed::Names(names));
            let (rows, now) = list(&app);
            assert_eq!(rows[2..4], ["Safari · Home (Test)", "Safari · Work"]);
            assert_eq!(rows[now], "Chrome");

            typed(&mut app, "chrome work");
            key(&mut app, KeyCode::Enter);
            assert_eq!(stored(), "Chrome · Work");
            assert!(screen(&mut app).contains("Chrome · Work ▾"));

            key(&mut app, KeyCode::Enter);
            land_safari_profiles(&mut app, "claude-2", Listed::Closed);
            has_all(
                &screen(&mut app),
                &["Chrome · Work ✓", "open it to list its profiles"],
            );
            key(&mut app, KeyCode::Esc);
            assert_eq!(stored(), "Chrome · Work");
        });
    });
}

/// The list's last line types one instead: a profile orion couldn't list,
/// or any app by name. A Safari profile asks for the permission its window
/// needs there and then; a bare Safari never does.
#[test]
fn a_links_browser_can_be_typed() {
    with_two_accounts(|_| {
        let mut app = App::new();
        on(&mut app, account("claude-2"), Set::Links);
        let mut answer = |was: &str, text: &str| {
            key(&mut app, KeyCode::Enter);
            typed(&mut app, "type a");
            key(&mut app, KeyCode::Enter);
            assert_eq!(line(&app), Some(was));
            write(&mut app, text);
            let cfg = Config::load();
            crate::open_url::typed(cfg.link_browser("claude-2"))
        };
        assert_eq!(answer("", "chrome Profile 1"), "Chrome Profile 1");
        assert_eq!(answer("Chrome Profile 1", ""), "", "the default browser");
        let (_, asked) = crate::accessibility::without(|| answer("", "safari"));
        assert_eq!(asked, 0);
        let (typed, asked) = crate::accessibility::without(|| answer("Safari", "safari Work"));
        assert_eq!((typed.as_str(), asked), ("Safari Work", 1));
    });
}

/// **Remove account** asks first, naming the sessions still on it, then
/// signs it out and takes it off the list; its folder stays.
#[test]
fn remove_account_asks_then_signs_out_and_removes() {
    with_two_accounts(|root| {
        std::fs::write(
            root.join(".claude-2/.claude.json"),
            r#"{"oauthAccount": {"emailAddress": "c@d.co"}}"#,
        )
        .unwrap();
        crate::claude_accounts::refresh_now();
        let mut app = App::new();
        on_the_second_account(&mut app);
        app.tree.agents[0].name = "fix the build".into();
        on(&mut app, account("claude-2"), Set::Remove);
        key(&mut app, KeyCode::Enter);
        has_all(
            asked(&app).unwrap(),
            &[
                "Sign c@d.co out and remove it from orion?",
                "1 session runs on it — fix the build",
                "~/.claude-2 keeps its settings and history",
            ],
        );
        has_all(&screen(&mut app), &["Enter remove", "Esc keep it"]);
        key(&mut app, KeyCode::Esc);
        assert_eq!(Config::load().claude_accounts.len(), 1);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        assert!(Config::load().claude_accounts.is_empty());
        let ran = claude_accounts::take_ran();
        assert_eq!(ran.len(), 1);
        assert_eq!(ran[0].args, ["auth", "logout"]);
        assert!(root.join(".claude-2").is_dir(), "its history stays");
        assert_eq!(place(&app), Some((account("claude"), Side::Menu)));
    });
}

/// The default account stays on the list: it can only be signed out, and
/// signed out it has no such row.
#[test]
fn the_default_account_only_signs_out() {
    with_two_accounts(|root| {
        let mut app = App::new();
        on(&mut app, account("claude"), Set::Remove);
        key(&mut app, KeyCode::Enter);
        assert!(asked(&app).unwrap().contains("It stays on the list"));
        key(&mut app, KeyCode::Enter);
        let ran = claude_accounts::take_ran();
        assert_eq!(ran[0].args, ["auth", "logout"]);
        assert!(ran[0].env.is_empty(), "the default account's own folder");
        std::fs::write(root.join(".claude.json"), "{}").unwrap();
        crate::claude_accounts::refresh_now();
        let (_, rows, _) = rows(&app, &Config::load());
        assert!(rows.iter().all(|row| row.set != Set::Remove));
    });
}

// ---- what isn't installed ----

/// `f` with only `programs` on the PATH.
fn with_programs(programs: &[&str], f: impl FnOnce()) {
    let dir = tempfile::tempdir().unwrap();
    for program in programs {
        std::fs::write(dir.path().join(program), "#!/bin/sh\n").unwrap();
    }
    let path = std::env::join_paths([dir.path()]).unwrap();
    crate::config::with_search_path(path, f);
}

/// Something a page names that this Mac hasn't got has a row that installs
/// it, saying the line Enter runs; with nothing missing there is none.
#[test]
fn a_missing_program_has_an_install_row() {
    let runs = |json: &str, page: Page, missing: Missing| {
        with_config_json(json, || {
            let mut app = App::new();
            on(&mut app, page, Set::Install(missing));
            assert_eq!(row(&app), Set::Install(missing));
            assert!(screen(&mut app).contains("not installed"));
            key(&mut app, KeyCode::Enter);
            let ran = crate::install::take_ran();
            assert_eq!(ran.len(), 1, "{ran:?}");
            ran[0].args.clone()
        })
    };
    with_programs(&["brew", "claude"], || {
        assert_eq!(
            runs(
                r#"{"outside_editor": "vscode"}"#,
                Page::General,
                Missing::Editor
            ),
            ["install", "--cask", "visual-studio-code"]
        );
        let vivaldi = r#"{"harnesses": {"claude": {"browser": {"app": "Vivaldi"}}}}"#;
        assert_eq!(
            runs(vivaldi, account("claude"), Missing::Browser),
            ["install", "--cask", "vivaldi"]
        );
        assert_eq!(
            runs("{}", Page::Harness("opencode".into()), Missing::Cli),
            ["-c", "curl -fsSL https://opencode.ai/install | bash"]
        );
        with_default_config(|| {
            let tools = crate::install::Tools::here;
            let cfg = Config::load();
            assert!(pages::plan(&cfg, &account("claude"), Missing::Cli, tools).is_none());
            assert!(pages::plan(&cfg, &Page::General, Missing::Editor, tools).is_none());
        });
    });
}

// ---- projects ----

/// Every project is a page of the menu, which scrolls to the one the
/// cursor is on, its settings whole beside it.
#[test]
fn many_projects_scroll_and_a_narrow_window_takes_turns() {
    with_default_config(|| {
        let mut app = many_projects(30);
        let page = Page::Project(ProjectId("extra25".into()));
        open_at(&mut app, page.clone(), Side::Menu, None);
        let text = draw_to_string(&mut app, 100, 26);
        has_all(&text, &["extra-25", "/tmp/extra-25"]);
        for spec in crate::config::PROJECT_SETTINGS {
            assert!(text.contains(spec.label), "{}: {text}", spec.label);
        }
        let menu = draw_to_string(&mut app, 60, 24);
        assert!(
            menu.contains("extra-24") && !menu.contains("Linear key"),
            "{menu}"
        );
        key(&mut app, KeyCode::Tab);
        let page = draw_to_string(&mut app, 60, 24);
        assert!(
            !page.contains("extra-24") && page.contains("Linear key"),
            "{page}"
        );
    });
}

/// Enter on a project's **Linear key** asks Linear with that project's
/// key, and the row says whose it is.
#[test]
fn a_projects_linear_key_is_tested() {
    with_default_config(|| {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join(".env.local"), "LINEAR_API_KEY=lin_fake\n").unwrap();
        let mut app = App::new();
        seed_tree(&mut app);
        app.tree.projects[0].repo_path = repo.path().into();
        on(&mut app, demo(), Set::Kind(SettingKind::LinearKey));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.linear_tx = Some(tx);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        crate::linear::with_graphql_stub(
            |key, _| {
                assert_eq!(key, "lin_fake");
                Ok(serde_json::json!({"data": {"viewer": {"name": "Ada", "email": "ada@x.dev"}}}))
            },
            || {
                rt.block_on(async {
                    key(&mut app, KeyCode::Enter);
                    let answer = rx.recv().await.expect("an answer");
                    crate::linear::land_answer(&mut app, answer);
                })
            },
        );
        has_all(&screen(&mut app), &["found in .env.local", "✓ Ada"]);
    });
}

/// **On worktree delete** is picked from its four, in words.
#[test]
fn a_projects_containers_are_picked_in_words() {
    with_default_config(|| {
        let mut app = App::new();
        seed_tree(&mut app);
        on(&mut app, demo(), Set::Kind(SettingKind::WorktreeContainers));
        key(&mut app, KeyCode::Enter);
        assert_eq!(list(&app).0[list(&app).1], "leave them");
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        let own = Config::load().project(Path::new("/tmp/demo"));
        assert_eq!(own.worktree_containers, "stop");
    });
}

// ---- presets and shortcuts ----

/// Presets are orion's on one tab and yours on the other. Enter edits one
/// and Esc comes back to its row; a new one is saved onto its own row; and
/// **Delete this preset**, at the foot of the editor, asks first and either
/// answer comes back here.
#[test]
fn presets_are_edited_made_and_deleted_and_come_back() {
    with_seeded_presets(|| {
        let mut app = App::new();
        let names = |tab: usize| -> Vec<String> {
            let (app, cfg) = (App::new(), Config::load());
            pages::rows(pages::items(&app, &cfg, &Page::Presets, tab))
                .into_iter()
                .map(|row| row.label)
                .collect()
        };
        assert_eq!(
            names(0).len(),
            crate::agent_presets::SystemPreset::ALL.len()
        );
        assert_eq!(names(1), ["reviewer", "scratch", "+ New preset"]);

        open_at(&mut app, Page::Presets, Side::Page, None);
        key(&mut app, KeyCode::Down);
        let ticket = row(&app);
        key(&mut app, KeyCode::Enter);
        let Some(Overlay::AgentPresetEditor(editor)) = &app.overlay else {
            panic!("the editor: {:?}", app.overlay)
        };
        assert_eq!(editor.name.as_str(), "Linear Ticket");
        assert!(!screen(&mut app).contains("Delete this preset"), "orion's");
        key(&mut app, KeyCode::Esc);
        assert_eq!(row(&app), ticket);

        on(&mut app, Page::Presets, Set::NewPreset);
        key(&mut app, KeyCode::Enter);
        assert!(
            !screen(&mut app).contains("Delete this preset"),
            "not one yet"
        );
        typed(&mut app, "tester");
        key(&mut app, KeyCode::Enter);
        let new_row = row(&app);
        let Set::Preset(index) = new_row else {
            panic!("{new_row:?}")
        };
        assert_eq!(crate::agent_presets::load_seeded()[index].name, "tester");

        let ask = |app: &mut App| {
            key(app, KeyCode::Enter);
            assert!(screen(app).contains("Delete this preset"));
            let Some(Overlay::AgentPresetEditor(editor)) = &mut app.overlay else {
                panic!("the editor")
            };
            editor.field = crate::preset_overlays::PresetField::Delete;
            key(app, KeyCode::Enter);
            assert!(matches!(&app.overlay, Some(Overlay::Confirm(_))));
        };
        ask(&mut app);
        key(&mut app, KeyCode::Esc);
        assert_eq!(row(&app), new_row, "kept");
        ask(&mut app);
        key(&mut app, KeyCode::Enter);
        assert_eq!(names(1), ["reviewer", "scratch", "+ New preset"]);
        assert_eq!(row(&app), Set::NewPreset, "what took its place");
    });
}

/// Every action is on some tab of Shortcuts with its chord, and none is
/// changed there: Enter says where they are.
#[test]
fn shortcuts_are_all_listed_and_only_to_be_read() {
    with_default_config(|| {
        let mut app = App::new();
        let cfg = Config::load();
        let page = Page::Shortcuts;
        let listed: usize = (0..page.tabs().len())
            .map(|tab| pages::rows(pages::items(&app, &cfg, &page, tab)).len())
            .sum();
        assert_eq!(listed, crate::keymap::ACTIONS.len());
        open_at(&mut app, page, Side::Page, None);
        has_all(&screen(&mut app), &["Navigate", "Focus left", "←"]);
        key(&mut app, KeyCode::Enter);
        assert!(notice(&app).unwrap().contains("keybindings"));
        assert!(Config::load().keybindings.is_empty());
    });
}

// ---- the factory and the connections ----

#[test]
fn the_factorys_rows_change_it() {
    with_default_config(|| {
        let mut app = App::new();
        on(&mut app, Page::Factory, Set::Cap);
        key(&mut app, KeyCode::Enter);
        typed(&mut app, "7");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.automations.settings.max_running, 7);
        on(&mut app, Page::Factory, Set::LocalE2e);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        let saved = Config::load().automations;
        assert_eq!(saved.max_running, 7);
        assert_eq!(
            saved.local_e2e,
            crate::automations::config::LocalE2e::Covering
        );

        let bug_fixer = || Page::Automation(Automation::BugFixer);
        on(&mut app, bug_fixer(), Set::Automation(SettingRow::On));
        key(&mut app, KeyCode::Enter);
        assert!(app.automations.is_on(Automation::BugFixer));
        assert_eq!(bug_fixer().state(&app, &Config::load()), "on");
        on(
            &mut app,
            bug_fixer(),
            Set::Automation(SettingRow::ExtraSteer),
        );
        key(&mut app, KeyCode::Enter);
        write(&mut app, "Be quick.");
        let own = Config::load().automations.of(Automation::BugFixer);
        assert_eq!(own.extra_steer, "Be quick.");

        let review = || Page::Automation(Automation::WeekReview);
        on(&mut app, review(), Set::Automation(SettingRow::When));
        key(&mut app, KeyCode::Enter);
        assert_eq!(line(&app), Some("Fri 08:30"));
        write(&mut app, "whenever");
        assert_eq!(line(&app), Some("whenever"), "refused, with why");
        assert!(notice(&app).is_some());
        write(&mut app, "Mon 09:00");
        assert!(line(&app).is_none());
        assert!(screen(&mut app).contains("Mon 09:00"));
        on(&mut app, review(), Set::Automation(SettingRow::Whose));
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        let own = Config::load().automations.of(Automation::WeekReview);
        assert_eq!(own.whose, crate::automations::config::Whose::WholeTeam);
    });
}

/// An automation is told by its own preset until another is picked, and
/// picking its own again keeps none.
#[test]
fn an_automations_preset_is_picked_from_them_all() {
    with_seeded_presets(|| {
        let mut app = App::new();
        let page = Page::Automation(Automation::BugFixer);
        on(&mut app, page, Set::Automation(SettingRow::Preset));
        let picked = || Config::load().automations.of(Automation::BugFixer).preset;
        key(&mut app, KeyCode::Enter);
        assert!(list(&app).0[list(&app).1].starts_with("Bug fixer"));
        typed(&mut app, "reviewer");
        key(&mut app, KeyCode::Enter);
        assert_eq!(picked().as_deref(), Some("reviewer"));
        key(&mut app, KeyCode::Enter);
        typed(&mut app, "bug fixer");
        key(&mut app, KeyCode::Enter);
        assert_eq!(picked(), None);
    });
}

/// Microsoft 365 with no app id in the config: Enter asks for the two IDs,
/// Esc and an empty box save nothing, a value that is no ID keeps the box
/// up as typed, and the second ID saves both — config.json's other keys
/// kept — and starts the sign-in. Both pasted on one line skip the second
/// box. Its last row then undoes it a step at a time.
#[test]
fn microsoft_asks_for_the_app_ids_and_saves_them() {
    const CLIENT: &str = "3f1c2a7e-9b4d-4e21-8c55-1a2b3c4d5e6f";
    const TENANT: &str = "72f988bf-86f1-41af-91ab-2d7cd011db47";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, r#"{ "from_a_newer_orion": { "kept": true } }"#).unwrap();
    crate::config::with_config_path(path.clone(), || {
        let asking = |app: &App| match &app.overlay {
            Some(Overlay::Prompt(p)) => match &p.kind {
                crate::app::PromptKind::MicrosoftAppId { client_id } => {
                    Some((client_id.clone(), p.input.as_str().to_string()))
                }
                other => panic!("another box is up: {other:?}"),
            },
            _ => None,
        };
        let ms = || Config::load().microsoft;
        let none = crate::config::MicrosoftSettings::default();
        let status = || Set::Kind(SettingKind::Connection(Connection::Microsoft));
        let undo = || Set::Disconnect(Connection::Microsoft);
        let mut app = App::new();
        on(&mut app, Page::Microsoft, status());
        let (_, all, _) = rows(&app, &Config::load());
        assert!(all.iter().all(|row| row.set != undo()), "nothing to undo");

        key(&mut app, KeyCode::Enter);
        assert_eq!(asking(&app), Some((None, String::new())));
        key(&mut app, KeyCode::Esc);
        assert_eq!(
            (place(&app), row(&app)),
            (Some((Page::Microsoft, Side::Page)), status())
        );
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        assert!(asking(&app).is_none(), "an empty box is Esc");
        assert_eq!(ms(), none);

        key(&mut app, KeyCode::Enter);
        typed(&mut app, "nope");
        key(&mut app, KeyCode::Enter);
        assert_eq!(asking(&app), Some((None, "nope".into())));
        assert!(app.flash.as_ref().unwrap().text.contains("not an ID"));
        // In capitals with spaces round it, then Esc on the second box.
        key_with(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        typed(&mut app, &format!(" {} ", CLIENT.to_uppercase()));
        key(&mut app, KeyCode::Enter);
        assert_eq!(asking(&app), Some((Some(CLIENT.into()), String::new())));
        key(&mut app, KeyCode::Esc);
        assert_eq!(ms(), none);

        // With no loop to run the sign-in on here, it says it can't.
        key(&mut app, KeyCode::Enter);
        typed(&mut app, CLIENT);
        key(&mut app, KeyCode::Enter);
        typed(&mut app, TENANT);
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            (ms().client_id, ms().tenant),
            (CLIENT.into(), TENANT.into())
        );
        assert_eq!(
            notice(&app),
            Some("Microsoft 365 can't be reached from here")
        );
        let file = std::fs::read_to_string(&path).unwrap();
        let file: serde_json::Value = serde_json::from_str(&file).unwrap();
        assert_eq!(file["from_a_newer_orion"]["kept"], true);

        // Nobody signed in: what is left to undo is the IDs.
        on(&mut app, Page::Microsoft, undo());
        assert!(screen(&mut app).contains("Forget the app's IDs"));
        key(&mut app, KeyCode::Enter);
        assert!(asked(&app).is_some());
        key(&mut app, KeyCode::Enter);
        assert_eq!(ms(), none);

        on(&mut app, Page::Microsoft, status());
        key(&mut app, KeyCode::Enter);
        view_or_prompt_paste(&mut app, &format!("{CLIENT}\n{TENANT}"));
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            (ms().client_id, ms().tenant),
            (CLIENT.into(), TENANT.into())
        );

        // Signed in, the same row signs out and keeps the IDs.
        app.microsoft.email = Some("ada@x.dev".into());
        on(&mut app, Page::Microsoft, undo());
        assert!(screen(&mut app).contains("Sign out"));
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        assert_eq!(notice(&app), Some("signed out ada@x.dev"));
        assert_eq!(ms().client_id, CLIENT);
        assert_eq!(app.microsoft.sign_in, crate::microsoft::SignIn::Idle);
    });
}

fn view_or_prompt_paste(app: &mut App, text: &str) {
    assert!(crate::event_loop::paste_into_overlay(app, text));
}

/// **Connections** and **Claude accounts** in the COMMAND PALETTE open the
/// menu there.
#[test]
fn the_palette_opens_the_accounts_and_the_connections() {
    use crate::keymap::Action;
    with_two_accounts(|_| {
        let mut app = App::new();
        crate::event_loop::run_action(&mut app, Action::ClaudeAccounts);
        assert_eq!(place(&app), Some((account("claude"), Side::Menu)));
        crate::event_loop::run_action(&mut app, Action::Connections);
        assert_eq!(place(&app), Some((Page::Away, Side::Menu)));
    });
}

// ---- the mouse, a paste, the frame ----

/// A click puts the cursor where it lands, and on what it is already on is
/// Enter: a page, a row, an option, a tab, a search's find.
#[test]
fn a_click_is_the_cursor_and_a_second_is_enter() {
    with_default_config(|| {
        let mut app = App::new();
        seed_tree(&mut app);
        open(&mut app);
        let project = |t: &Target| matches!(t, Target::Page(p) if *p == demo());
        click_on(&mut app, project);
        assert_eq!(place(&app), Some((demo(), Side::Menu)));
        click_on(&mut app, project);
        assert_eq!(place(&app), Some((demo(), Side::Page)));

        let learns = Set::Kind(SettingKind::Knowledge);
        let is_learns = |t: &Target| matches!(t, Target::Row(set) if *set == learns);
        click_on(&mut app, is_learns);
        assert_eq!(row(&app), learns);
        assert!(Config::load().projects.is_empty());
        click_on(&mut app, is_learns);
        assert!(Config::load().knowledge_on(Path::new("/tmp/demo")));

        on(&mut app, Page::General, Set::Kind(SettingKind::Theme));
        key(&mut app, KeyCode::Enter);
        click_on(&mut app, |t| matches!(t, Target::Option(1)));
        assert_eq!(Config::load().theme, crate::theme::THEMES[1]);

        open_at(&mut app, Page::Presets, Side::Menu, None);
        click_on(&mut app, |t| matches!(t, Target::Tab(1)));
        assert_eq!(tab(&app, &Page::Presets), 1);

        click_on(&mut app, |t| matches!(t, Target::Filter));
        assert_eq!(app.settings.side, Side::Menu);
        typed(&mut app, "quiet");
        click_on(&mut app, |t| matches!(t, Target::Hit(0)));
        assert_eq!(place(&app), Some((Page::Away, Side::Page)));
    });
}

/// A paste goes where the caret is: the filter from the menu, the line
/// being typed on a page, and nowhere with neither.
#[test]
fn a_paste_goes_where_the_caret_is() {
    with_default_config(|| {
        let mut app = App::new();
        seed_tree(&mut app);
        open(&mut app);
        assert!(paste(&mut app, "quiet"));
        assert_eq!(place(&app).unwrap().0, Page::Away);
        on(&mut app, demo(), Set::Kind(SettingKind::BaseBranch));
        assert!(!paste(&mut app, "dev"));
        key(&mut app, KeyCode::Enter);
        assert!(paste(&mut app, "dev"));
        assert_eq!(line(&app), Some("dev"));
    });
}

/// Every page draws at any size, whatever Enter opens on its rows too, and
/// its border spells only keys of the table.
#[test]
fn every_page_draws_at_any_size() {
    with_two_accounts(|_| {
        let mut app = App::new();
        seed_tree(&mut app);
        let all = pages::pages(&app, &Config::load());
        for page in all {
            for side in [Side::Menu, Side::Page] {
                for tab in 0..page.tabs().len().max(1) {
                    open_at(&mut app, page.clone(), side, None);
                    show_tab(&mut app, &page, tab);
                    for (w, h) in [(120, 40), (80, 24), (40, 10), (12, 4), (1, 1)] {
                        draw_to_string(&mut app, w, h);
                    }
                    let (_, rows, at) = rows(&app, &Config::load());
                    if side == Side::Page {
                        for (n, row) in rows.iter().enumerate() {
                            if !matches!(row.value, Value::Pick(_) | Value::Text(_)) {
                                continue;
                            }
                            put_cursor(&mut app, &page, &rows, n);
                            act::enter(&mut app);
                            for (w, h) in [(120, 40), (60, 12), (12, 4), (1, 1)] {
                                draw_to_string(&mut app, w, h);
                            }
                            shut(&mut app);
                        }
                        put_cursor(&mut app, &page, &rows, at);
                    }
                    let keys = hints(&app, view(&app).unwrap(), &page, rows.get(at));
                    crate::hints::assert_hints_from(&keys, keys::ALL);
                }
            }
        }
    });
}

/// What Enter does is for the row it was opened on: with that row's
/// account or project gone meanwhile, nothing is changed and it says so.
#[test]
fn a_row_that_went_while_open_changes_nothing() {
    with_two_accounts(|_| {
        let mut app = App::new();
        // The default account's own way out is where its page would land.
        on(&mut app, account("claude"), Set::Remove);
        on(&mut app, account("claude-2"), Set::Remove);
        key(&mut app, KeyCode::Enter);
        claude_accounts::remove("claude-2").unwrap();
        claude_accounts::take_ran();
        key(&mut app, KeyCode::Enter);
        assert!(claude_accounts::take_ran().is_empty(), "nobody signed out");
        assert_eq!(notice(&app), Some(act::GONE));
        assert!(view(&app).unwrap().open.is_none());
    });
    with_default_config(|| {
        let mut app = many_projects(2);
        let ids: Vec<_> = app.tree.projects.iter().map(|p| p.id.clone()).collect();
        let base = Set::Kind(SettingKind::BaseBranch);
        on(&mut app, Page::Project(ids[1].clone()), base);
        key(&mut app, KeyCode::Enter);
        typed(&mut app, "release/2");
        app.tree.projects.retain(|p| p.id != ids[1]);
        // Drawn without it, the line is no longer up on another's row.
        assert!(screen(&mut app).contains(act::GONE));
        assert!(view(&app).unwrap().open.is_none());
        assert!(Config::load().projects.is_empty());
    });
}

/// Enter on a search that found nothing goes nowhere.
#[test]
fn a_search_that_found_nothing_leads_nowhere() {
    with_default_config(|| {
        let mut app = App::new();
        open(&mut app);
        typed(&mut app, "themezz");
        for code in [KeyCode::Enter, KeyCode::Tab] {
            key(&mut app, code);
            assert_eq!(app.settings.side, Side::Menu);
            assert!(view(&app).unwrap().searching());
        }
    });
}

/// The Shortcuts tabs are all on screen at any width with room for them,
/// one panel or two.
#[test]
fn every_shortcuts_tab_is_on_screen() {
    with_default_config(|| {
        let mut app = App::new();
        open_at(&mut app, Page::Shortcuts, Side::Page, None);
        for width in [60, 80, 90, 92, 100, 120] {
            let text = draw_to_string(&mut app, width, 30);
            for tab in Page::Shortcuts.tabs() {
                assert!(text.contains(tab.as_str()), "{tab} at {width}:\n{text}");
            }
        }
    });
}

/// A typed row too long for its line runs on to the next ones.
#[test]
fn a_long_line_wraps_on_the_page() {
    with_default_config(|| {
        let mut app = App::new();
        seed_tree(&mut app);
        let id = app.tree.projects[0].id.clone();
        on(&mut app, Page::Project(id), Set::Kind(SettingKind::About));
        key(&mut app, KeyCode::Enter);
        write(
            &mut app,
            "A web app where teams plan their week, share decks and see what \
             everyone is waiting on before standup",
        );
        let text = screen(&mut app);
        for part in ["A web app where teams", "before standup"] {
            assert!(text.contains(part), "{part}:\n{text}");
        }
    });
}
