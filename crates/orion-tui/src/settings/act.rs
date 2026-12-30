//! What Enter does in SETTINGS: a row changed, the list, the line and the
//! question that open under one, and what each of those answers. Every
//! change goes to config.json — or wherever that row is kept — as it is
//! made, and the running orion takes it on at once.

use orion_core::harness::LinkBrowser;

use super::pages::DEFAULT_BROWSER;
use super::pages::{self, Missing, Page, Row, Set, Value};
use super::{put_cursor, rows, say, shut, view_mut, warn, Asked, Open, Pick, Side};
use crate::app::{App, Overlay};
use crate::automations::config::{LocalE2e, Whose, MAX_RUNNING_RANGE};
use crate::automations::view::{change_settings, AutomationsView};
use crate::automations::{Automation, SettingRow};
use crate::claude_accounts;
use crate::config::{AwayField, Choice, Config, Connection, HarnessField, SettingKind};
use crate::safari_profile::Listed;
use crate::text_input::TextInput;
use crate::view_jobs::Answer;

/// The last line of the browsers' list: one that isn't on it, typed.
const TYPE_A_BROWSER: &str = "Type a browser and profile…";
/// What Enter says when the row it was for has gone.
pub(super) const GONE: &str = "what that was for has gone, so nothing was changed";
/// What a Shortcuts row says to Enter.
pub(super) const SHORTCUTS_ARE_HAND_EDITED: &str =
    "shortcuts change in config.json: \"keybindings\": {\"<action id>\": \"<chord>\"}";

/// The page on show and the row the cursor is on.
fn here(app: &App, cfg: &Config) -> Option<(Page, Row)> {
    let (page, mut rows, at) = rows(app, cfg);
    (at < rows.len()).then(|| (page, rows.swap_remove(at)))
}

/// The checkout of the project whose page is on show.
fn repo(app: &App, page: &Page) -> Option<std::path::PathBuf> {
    match page {
        Page::Project(id) => pages::project(app, id).map(|(_, repo)| repo),
        _ => None,
    }
}

fn open(app: &mut App, what: Open) {
    let on = here(app, &Config::load()).map(|(page, row)| (page, row.set));
    if let Some(view) = view_mut(app) {
        view.open = Some(what);
        view.opened_on = on;
    }
}

/// The row what is open was opened on, for Enter to act on. None when the
/// cursor is no longer there — its project or account went meanwhile, and
/// the page with it — which closes it, nothing changed.
fn opened_on(app: &mut App, cfg: &Config) -> Option<(Page, Row)> {
    let found = here(app, cfg).filter(|(page, row)| {
        let on = super::view(app).and_then(|v| v.opened_on.as_ref());
        on.is_some_and(|(its_page, set)| its_page == page && *set == row.set)
    });
    if found.is_none() {
        shut(app);
        warn(app, GONE);
    }
    found
}

fn ask(app: &mut App, says: String, verb: &'static str) {
    open(app, Open::Ask(Asked { says, verb }));
}

/// Enter on the row the cursor is on.
pub(super) fn enter(app: &mut App) {
    let cfg = Config::load();
    let (page, rows, at) = rows(app, &cfg);
    // The cursor holds on to the row while something is open on it.
    put_cursor(app, &page, &rows, at);
    let Some(row) = rows.get(at) else {
        return;
    };
    match &row.value {
        Value::Switch(_) => switch(app, cfg, &page, &row.set),
        Value::Pick(_) => {
            let (options, now) = options(app, &cfg, &page, &row.set);
            open(app, Open::Pick(Pick::new(options, now)));
            if let (Set::Links, Page::Account(id)) = (&row.set, &page) {
                ask_safari(app, id);
            }
        }
        Value::Text(_) => {
            let text = stored(app, &cfg, &page, &row.set);
            open(app, Open::Type(TextInput::with_text(text)));
        }
        Value::Act(_) | Value::Fact(_) => act(app, &cfg, &page, row),
    }
}

/// Write `cfg` and take it on; false, the footer saying why, when it
/// didn't land.
fn save(app: &mut App, cfg: &Config) -> bool {
    let saved = crate::event_loop::save_config(app, cfg);
    if saved {
        crate::event_loop::apply_config(app, cfg);
    }
    saved
}

// ---- switches ----

fn switch(app: &mut App, mut cfg: Config, page: &Page, set: &Set) {
    match (set, page) {
        (Set::Automation(_), Page::Automation(which)) => {
            return crate::automations::toggle(app, *which)
        }
        (Set::Field(_), Page::Account(id) | Page::Harness(id)) => {
            cfg.toggle_harness(id);
            if orion_core::harness::usable(&cfg.harness_registry()).is_empty() {
                // Refused here, where the user is looking, rather than leave
                // `n` with nothing to offer later.
                return warn(app, "keep at least one agent enabled");
            }
        }
        (Set::Kind(kind), _) => match repo(app, page) {
            Some(repo) => cfg.toggle_project(&repo, *kind),
            None => cfg.toggle(*kind),
        },
        _ => return,
    }
    save(app, &cfg);
}

// ---- lists ----

/// Everything the row can be set to, and the word of the one it is.
fn options(app: &App, cfg: &Config, page: &Page, set: &Set) -> (Vec<Choice>, String) {
    let settings = &app.automations.settings;
    match (set, page) {
        (Set::Kind(SettingKind::WorktreeContainers), _) => {
            let now = repo(app, page).map(|repo| cfg.project(&repo).containers());
            (
                cfg.choices(SettingKind::WorktreeContainers),
                now.map_or_else(String::new, |now| now.as_str().into()),
            )
        }
        (Set::Kind(kind), _) => (cfg.choices(*kind), cfg.chosen(*kind)),
        (Set::Field(field), Page::Account(id) | Page::Harness(id)) => {
            let entry = cfg.effective_harness_by_id(id);
            let now = match field {
                HarnessField::Effort => entry.effort.default,
                _ => entry.model.default,
            };
            (cfg.agent_choices(id, *field), now)
        }
        (Set::Links, Page::Account(id)) => (
            browsers(cfg, id, &Listed::Names(Vec::new())),
            crate::open_url::typed(cfg.link_browser(id)),
        ),
        (Set::Colour, Page::Account(id)) => {
            let tints = 0..crate::theme::ACCOUNT_TINTS.len();
            let now = claude_accounts::tag_of(id).map_or(0, |tag| tag.tint % tints.len());
            let choices = tints
                .map(|tint| Choice::new(tint.to_string(), pages::tint_name(tint)))
                .collect();
            (choices, now.to_string())
        }
        (Set::Cap, _) => {
            let choices = MAX_RUNNING_RANGE.map(|n| Choice::plain(&n.to_string()));
            (choices.collect(), settings.cap().to_string())
        }
        (Set::BackgroundAccount, _) => {
            use crate::automations::account;
            let choices = account::choices(cfg).into_iter().map(|id| match id {
                None => Choice::new("", account::DEFAULT_AGENT),
                Some(id) => {
                    let entry = cfg.effective_harness_by_id(&id);
                    Choice::new(id, entry.display_label())
                }
            });
            let now = account::chosen(cfg).map(|entry| entry.id);
            (choices.collect(), now.unwrap_or_default())
        }
        (Set::LocalE2e, _) => {
            let both = [LocalE2e::Never, LocalE2e::Covering];
            let choices = both.map(|rule| Choice::plain(rule.label())).to_vec();
            (choices, settings.local_e2e.label().into())
        }
        (Set::Automation(SettingRow::Whose), Page::Automation(which)) => {
            let both = [Whose::JustMe, Whose::WholeTeam];
            let choices = both.map(|whose| Choice::plain(whose.label())).to_vec();
            (choices, settings.of(*which).whose.label().into())
        }
        (Set::Automation(SettingRow::Preset), Page::Automation(which)) => {
            let choices = crate::agent_presets::load_seeded()
                .into_iter()
                .map(|p| {
                    let label = format!("{} · {}", p.name, p.spec_label());
                    Choice::new(p.name, label)
                })
                .collect();
            (
                choices,
                crate::automations::preset_of(settings, *which).name,
            )
        }
        _ => Default::default(),
    }
}

/// The cursor moved in the open list. A sound's plays each as it comes
/// under it, so the choice is made by ear.
pub(super) fn moved_through_list(app: &mut App) {
    let mut cfg = Config::load();
    let Some((
        _,
        Row {
            set: Set::Kind(kind),
            ..
        },
    )) = here(app, &cfg)
    else {
        return;
    };
    let Some(word) = picked(app) else {
        return;
    };
    cfg.choose(kind, &word);
    app.pending_sound_preview = match kind {
        SettingKind::DoneSound => cfg.done_sound(),
        SettingKind::FeedbackSound => cfg.feedback_sound(),
        _ => return,
    };
}

/// The word under the open list's cursor.
fn picked(app: &mut App) -> Option<String> {
    match view_mut(app)?.open.as_ref()? {
        Open::Pick(pick) => pick.shown().get(pick.at).map(|c| c.word.clone()),
        _ => None,
    }
}

/// Enter in a list: the row is what the cursor is on.
pub(super) fn choose(app: &mut App) {
    let Some(word) = picked(app) else {
        return;
    };
    let mut cfg = Config::load();
    let Some((page, row)) = opened_on(app, &cfg) else {
        return;
    };
    shut(app);
    match (&row.set, &page) {
        (Set::Links, Page::Account(id)) => {
            return match word.as_str() {
                TYPE_A_BROWSER => {
                    let now = crate::open_url::typed(cfg.link_browser(id));
                    open(app, Open::Type(TextInput::with_text(now)));
                }
                typed => set_browser(app, cfg, id, typed),
            }
        }
        (Set::Colour, Page::Account(id)) => {
            let tint = word.parse().unwrap_or_default();
            let set = claude_accounts::set_tint(id, tint);
            claude_accounts::request_refresh(app, true);
            if set.is_err() {
                say(app, set.map(|()| ""));
            }
            return;
        }
        (Set::Cap, _) => {
            let cap = word.parse().ok();
            return change_settings(app, |s| s.max_running = cap.unwrap_or(s.max_running));
        }
        (Set::BackgroundAccount, _) => {
            let id = (!word.is_empty()).then_some(word);
            return crate::automations::account::set(app, id);
        }
        (Set::LocalE2e, _) => {
            let rule = match word == LocalE2e::Covering.label() {
                true => LocalE2e::Covering,
                false => LocalE2e::Never,
            };
            return change_settings(app, |s| s.local_e2e = rule);
        }
        (Set::Automation(row), Page::Automation(which)) => {
            return change_settings(app, |s| {
                let own = s.of_mut(*which);
                match row {
                    SettingRow::Whose if word == Whose::WholeTeam.label() => {
                        own.whose = Whose::WholeTeam
                    }
                    SettingRow::Whose => own.whose = Whose::JustMe,
                    // Its own SYSTEM PRESET is what it is told by with none
                    // named.
                    _ => {
                        let its_own = word.trim().eq_ignore_ascii_case(which.preset().name());
                        own.preset = (!its_own).then_some(word);
                    }
                }
            });
        }
        (Set::Field(field), Page::Account(id) | Page::Harness(id)) => {
            cfg.choose_agent(id, *field, &word)
        }
        (Set::Kind(kind), _) => match repo(app, &page) {
            Some(repo) => cfg.set_containers(&repo, &word),
            None => cfg.choose(*kind, &word),
        },
        _ => return,
    }
    save(app, &cfg);
}

// ---- the browser an account's links open in ----

/// Safari has to be asked for its profiles, which takes it a second.
fn ask_safari(app: &App, id: &str) {
    if let Some(jobs) = &app.view_jobs {
        let id = id.to_string();
        jobs.run_detached(move || {
            let listed = crate::safari_profile::profiles();
            Some(Answer::SafariProfiles { id, listed })
        });
    }
}

/// Safari has answered: its profiles go into account `id`'s list, if that
/// is still open, what was typed and the cursor as they were.
pub(crate) fn land_safari_profiles(app: &mut App, id: &str, listed: Listed) {
    let cfg = Config::load();
    let on_it = matches!(
        here(app, &cfg),
        Some((Page::Account(on), Row { set: Set::Links, .. })) if on == id
    );
    if !on_it {
        return;
    }
    if let Some(Open::Pick(pick)) = view_mut(app).and_then(|v| v.open.as_mut()) {
        let on = pick.shown().get(pick.at).map(|c| c.word.clone());
        pick.options = browsers(&cfg, id, &listed);
        let at = pick
            .shown()
            .iter()
            .position(|c| Some(&c.word) == on.as_ref());
        pick.at = at.unwrap_or(0);
        app.dirty = true;
    }
}

/// The default browser, this Mac's with their profiles, the one picked if
/// it is none of those, then the way to type one.
fn browsers(cfg: &Config, id: &str, safari: &Listed) -> Vec<Choice> {
    let current = cfg.link_browser(id);
    let names: &[String] = match safari {
        Listed::Names(names) => names,
        Listed::Closed => &[],
    };
    let mut picks: Vec<LinkBrowser> = crate::open_url::picks(names);
    if let Some(current) = current.filter(|now| !picks.contains(now)) {
        picks.insert(0, current.clone());
    }
    let choice = |browser: &LinkBrowser| {
        let mut label = crate::open_url::name(Some(browser));
        let bare_safari = browser.app == "Safari" && browser.profile.is_none();
        if bare_safari && *safari == Listed::Closed {
            label.push_str(" · open it to list its profiles");
        }
        Choice::new(crate::open_url::typed(Some(browser)), label)
    };
    std::iter::once(Choice::new("", DEFAULT_BROWSER))
        .chain(picks.iter().map(choice))
        .chain([Choice::plain(TYPE_A_BROWSER)])
        .collect()
}

/// Account `id`'s links open in the browser `typed` names from now on. A
/// Safari profile may need its window opened, so macOS is asked for
/// ACCESSIBILITY there and then when orion hasn't got it.
fn set_browser(app: &mut App, mut cfg: Config, id: &str, typed: &str) {
    cfg.set_link_browser(id, crate::open_url::parse(typed));
    if !save(app, &cfg) {
        return;
    }
    if crate::open_url::needs_accessibility(cfg.link_browser(id)) {
        crate::accessibility::ask();
        let note = format!(
            "So Orion can open that profile's window, {}",
            crate::accessibility::WHERE
        );
        say(app, Ok(note));
    }
}

// ---- typed lines ----

/// What the row's line starts as: what is kept, never what an empty one
/// reads as.
fn stored(app: &App, cfg: &Config, page: &Page, set: &Set) -> String {
    match (set, page) {
        (Set::Nickname, Page::Account(id)) => claude_accounts::current_name(cfg, id),
        (Set::Letter, Page::Account(id)) => claude_accounts::chip_icon(cfg, id),
        (Set::Automation(row), Page::Automation(which)) => {
            pages::automation_text(app, *which, *row)
        }
        (Set::Kind(kind), _) => match repo(app, page) {
            Some(repo) => cfg.project_text_value(&repo, *kind),
            None => cfg.text_value(*kind),
        },
        _ => String::new(),
    }
}

/// Enter on a typed line: kept, or refused with why and the line left as
/// typed.
pub(super) fn submit(app: &mut App) {
    let Some(Open::Type(input)) = view_mut(app).and_then(|v| v.open.as_ref()) else {
        return;
    };
    let typed = input.trim().to_string();
    let cfg = Config::load();
    let Some((page, row)) = opened_on(app, &cfg) else {
        return;
    };
    let done = match (&row.set, &page) {
        (Set::Email, _) => return add_account(app, &typed),
        (Set::SignedIn, Page::Account(id)) => {
            let id = id.clone();
            shut(app);
            claude_accounts::sign_in(app, &id, Some(&typed));
            return;
        }
        (Set::Links, Page::Account(id)) => {
            shut(app);
            return set_browser(app, cfg, id, &typed);
        }
        (Set::Nickname, Page::Account(id)) => {
            let renamed = claude_accounts::rename(id, &typed);
            claude_accounts::request_refresh(app, true);
            renamed
        }
        (Set::Letter, Page::Account(id)) => {
            let set = claude_accounts::set_chip_mark(id, &typed);
            claude_accounts::request_refresh(app, true);
            set
        }
        (Set::Automation(row), Page::Automation(which)) => {
            crate::automations::write_text(app, *which, *row, &typed)
        }
        (Set::Kind(kind), _) => write_setting(app, cfg, &page, *kind, &typed),
        _ => return,
    };
    match done {
        Ok(_) => shut(app),
        Err(why) => warn(app, why),
    }
}

fn write_setting(
    app: &mut App,
    mut cfg: Config,
    page: &Page,
    kind: SettingKind,
    typed: &str,
) -> Result<String, String> {
    match repo(app, page) {
        Some(repo) => {
            cfg.set_project_text(&repo, kind, typed);
        }
        None => cfg.set_text(kind, typed)?,
    }
    match save(app, &cfg) {
        true => Ok(String::new()),
        false => Err("config.json couldn't be written, so that isn't kept".into()),
    }
}

/// The new account's email typed: add it, go to its page and sign it in —
/// or go to the account that email already has. Nothing typed leaves the
/// email to the browser.
fn add_account(app: &mut App, email: &str) {
    let added = match claude_accounts::add(email) {
        Ok(added) => added,
        Err(why) => return warn(app, why),
    };
    claude_accounts::request_refresh(app, true);
    super::open_at(app, Page::Account(added.id.clone()), Side::Page, None);
    say(app, Ok(added.note));
    if added.sign_in {
        claude_accounts::sign_in(app, &added.id, Some(email));
    }
}

// ---- rows that do something ----

fn act(app: &mut App, cfg: &Config, page: &Page, row: &Row) {
    match (&row.set, page) {
        (Set::SignedIn, Page::Account(id)) => {
            let email = pages::email_of(cfg, id)
                .unwrap_or_else(|| claude_accounts::email_to_sign_in(cfg, id));
            open(app, Open::Type(TextInput::with_text(email)));
        }
        (Set::Remove, Page::Account(id)) => {
            let says = removing(app, cfg, id);
            ask(app, says, row.verb);
        }
        (Set::Install(missing), _) => install(app, cfg, page, *missing),
        (Set::Rewrite, _) => {
            if let Some(repo) = repo(app, page) {
                let note = crate::projects::rewrite(app, &repo);
                say(app, Ok(note));
            }
        }
        (Set::Kind(SettingKind::LinearKey), _) => {
            if let Some(repo) = repo(app, page) {
                crate::linear::test_connection(app, repo);
            }
        }
        (Set::Kind(SettingKind::Away(AwayField::ByHand)), _) => crate::phone::toggle_away(app),
        (Set::Kind(SettingKind::Connection(connection)), _) => connect(app, cfg, *connection),
        (Set::Disconnect(connection), _) => disconnecting(app, cfg, *connection, row.verb),
        (Set::ResetAll, _) => ask(
            app,
            "Put every setting back to its default: theme, editor, what agents start with, the \
             grid's layout, every project's settings and all shortcuts? config.json is rewritten \
             and config.local.json removed; this can't be undone."
                .into(),
            row.verb,
        ),
        (Set::Automation(SettingRow::Labels), Page::Automation(which)) => pick_labels(app, *which),
        (Set::Preset(at), _) => {
            let presets = crate::agent_presets::load_seeded();
            let preset = presets.get(*at).map(|preset| (*at, preset));
            crate::preset_overlays::open_editor_from_settings(app, preset);
        }
        (Set::NewPreset, _) => crate::preset_overlays::open_editor_from_settings(app, None),
        (Set::Shortcut(_), _) => say(app, Ok(SHORTCUTS_ARE_HAND_EDITED)),
        _ => {}
    }
}

/// The row reads the line it runs, so Enter is the go-ahead.
fn install(app: &mut App, cfg: &Config, page: &Page, missing: Missing) {
    let Some(plan) = pages::plan(cfg, page, missing, crate::install::Tools::here) else {
        return;
    };
    match plan.runnable() {
        true => {
            crate::install::run(app, &plan);
        }
        false => say(app, Ok(plan.question())),
    }
}

/// **Labels**: the pick of Linear's labels, in the AUTOMATIONS modal's
/// place, back on this page when it is done.
fn pick_labels(app: &mut App, which: Automation) {
    app.overlay = Some(Overlay::Automations(AutomationsView::default()));
    crate::automations::with_runner(app, which, |runner, app| {
        runner.edit(app, SettingRow::Labels)
    });
}

fn connect(app: &mut App, cfg: &Config, connection: Connection) {
    match connection {
        // Its three tokens' prompts, each coming back here.
        Connection::Slack => crate::phone::connect(app),
        // No app to sign in through yet: its two IDs' prompts first.
        Connection::Microsoft if !crate::microsoft::has_app(&cfg.microsoft) => {
            crate::microsoft::ask_app_id(app)
        }
        Connection::Microsoft => {
            let note = crate::microsoft::connect(app, &cfg.microsoft);
            say(app, Ok(note));
        }
    }
}

fn disconnecting(app: &mut App, cfg: &Config, connection: Connection, verb: &'static str) {
    use crate::microsoft::WayOut;
    let says = match connection {
        Connection::Slack => {
            "Disconnect Slack? Orion forgets its three tokens, and connecting again asks for them."
        }
        Connection::Microsoft => match crate::microsoft::way_out(app, &cfg.microsoft) {
            Some(WayOut::SignOut) => {
                "Sign out of Microsoft 365? Meetings and their takeaways stop until you sign in \
                 again."
            }
            Some(WayOut::ForgetApp) => {
                "Forget your organisation's client and tenant IDs? Connecting asks for them again."
            }
            // Only gives up on what is under way.
            _ => return disconnect(app, cfg, connection),
        },
    };
    ask(app, says.into(), verb);
}

fn disconnect(app: &mut App, cfg: &Config, connection: Connection) {
    match connection {
        Connection::Slack => crate::phone::disconnect(app),
        Connection::Microsoft => {
            let note = crate::microsoft::disconnect(app, &cfg.microsoft);
            say(app, Ok(note));
        }
    }
}

// ---- questions ----

/// Enter on a question: go ahead.
pub(super) fn confirm(app: &mut App) {
    let cfg = Config::load();
    let Some((page, row)) = opened_on(app, &cfg) else {
        return;
    };
    shut(app);
    match (&row.set, &page) {
        (Set::Remove, Page::Account(id)) if cfg.is_extra_account(id) => remove_account(app, id),
        (Set::Remove, Page::Account(id)) => {
            claude_accounts::sign_out(app, id);
        }
        (Set::Disconnect(connection), _) => disconnect(app, &cfg, *connection),
        (Set::ResetAll, _) => reset(app),
        _ => {}
    }
}

fn reset(app: &mut App) {
    match Config::reset_to_defaults() {
        Ok(cfg) => {
            crate::event_loop::apply_config(app, &cfg);
            app.keymap = cfg.keymap();
            say(app, Ok("every setting is back to its default"));
        }
        Err(err) => warn(app, format!("couldn't reset settings: {err}")),
    }
}

/// Take account `id` out, its page with it, and sign it out behind the
/// window.
fn remove_account(app: &mut App, id: &str) {
    let removed = claude_accounts::remove(id);
    claude_accounts::request_refresh(app, true);
    match removed {
        Ok(removed) => {
            super::open_accounts(app, None);
            if let Some(command) = removed.sign_out {
                claude_accounts::sign_out_removed(app, command);
            }
            say(app, Ok(removed.note));
        }
        Err(why) => warn(app, why),
    }
}

/// What **Remove account** asks — **Sign out** on the default account,
/// which isn't orion's to take off the list — naming the sessions it
/// strands and the way back.
fn removing(app: &App, cfg: &Config, id: &str) -> String {
    let entry = cfg.effective_harness_by_id(id);
    let dir = claude_accounts::dir_of(&entry)
        .map_or_else(|| id.to_string(), |dir| claude_accounts::tilde(&dir));
    let shown = entry.display_label();
    if !cfg.is_extra_account(id) {
        return format!(
            "Sign {shown} out of Claude Code? It stays on the list, and {dir} keeps its settings \
             and history; its sessions can't reach Claude until it is signed in again."
        );
    }
    let email = claude_accounts::email_of(&entry);
    let ask = match email {
        Some(_) => format!("Sign {shown} out and remove it from orion?"),
        None => format!("Remove {shown} from orion?"),
    };
    let sessions = stranded(app, cfg, id, email.as_deref());
    // Its email is what an add finds the folder by.
    let noted = email.unwrap_or_else(|| claude_accounts::email_to_sign_in(cfg, id));
    let back = match noted.is_empty() {
        true => "Sign it in first if you may want it back: an account comes back by its email."
            .to_string(),
        false => format!("Add {noted} again to pick up where it left off."),
    };
    format!("{ask} {sessions} {dir} keeps its settings and history. {back}")
}

/// The sessions removing account `id`, signed in as `email`, strands, and
/// where they can go instead.
fn stranded(app: &App, cfg: &Config, id: &str, email: Option<&str>) -> String {
    let names: Vec<String> = claude_accounts::sessions_on(&app.tree.agents, id)
        .iter()
        .map(|a| a.name.clone())
        .collect();
    if names.is_empty() {
        return "No session runs on it.".into();
    }
    let same = cfg.harness_registry().into_iter().find(|other| {
        other.id != id
            && claude_accounts::email_of(other)
                .zip(email)
                .is_some_and(|(theirs, ours)| theirs.eq_ignore_ascii_case(ours))
    });
    let how = crate::hints::act(
        &app.keymap,
        crate::keymap::Action::ContinueOn,
        "continue on",
    )
    .map_or_else(
        || "Continue on (right-click a session)".to_string(),
        |hint| format!("Continue on ({})", hint.key),
    );
    claude_accounts::stranded_note(&names, &how, same.as_ref().map(|s| s.display_label()))
        .replace('\n', " ")
}

/// The window back on the preset at `at` of the stored list: where the
/// PRESET EDITOR lands after a save.
pub(crate) fn show_preset(app: &mut App, at: usize) {
    super::open_at(app, Page::Presets, Side::Page, Some(Set::Preset(at)));
}
