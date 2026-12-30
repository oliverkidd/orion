//! What SETTINGS holds: the pages its menu lists, and each page's rows as
//! they stand — what a row is called, what it reads, what Enter does to it
//! and what the line under the page says about it. Read afresh whenever the
//! window draws or a key lands, so a row is never out of date; the cursor
//! is kept by what it is on ([`Set`]), not by its place.

use std::path::Path;

use orion_core::ProjectId;

use crate::agent_presets::{AgentPreset, SystemPreset};
use crate::app::App;
use crate::automations::{Automation, SettingRow};
use crate::claude_accounts::{self, SignIn};
use crate::config::{
    self, AccountRow, AwayField, Config, Connection, HarnessField, SettingKind, SettingSpec,
};
use crate::install::{Plan, Tools};

/// One page: a line of the menu.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum Page {
    #[default]
    General,
    Presets,
    Shortcuts,
    /// A Claude account, by its registry id.
    Account(String),
    /// Any other agent, by its registry id.
    Harness(String),
    AddAccount,
    Project(ProjectId),
    /// The factory's own rows: its limits and its account.
    Factory,
    Automation(Automation),
    Away,
    Slack,
    Microsoft,
    GithubLinear,
}

/// The menu's headings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Orion,
    Accounts,
    Projects,
    Factory,
    Connections,
}

impl Section {
    pub fn title(self) -> &'static str {
        match self {
            Section::Orion => "Orion",
            Section::Accounts => "Accounts",
            Section::Projects => "Projects",
            Section::Factory => "Factory",
            Section::Connections => "Connections",
        }
    }
}

/// Every page, in the menu's order.
pub fn pages(app: &App, cfg: &Config) -> Vec<Page> {
    let accounts = cfg.account_rows().into_iter().filter_map(|row| match row {
        AccountRow::Account(id) => Some(Page::Account(id)),
        AccountRow::Add => None,
    });
    let others = cfg
        .raw_harness_registry()
        .into_iter()
        .filter(|entry| !entry.is_claude_account())
        .map(|entry| Page::Harness(entry.id));
    let projects = app.tree.projects.iter();
    [Page::General, Page::Presets, Page::Shortcuts]
        .into_iter()
        .chain(accounts)
        .chain(others)
        .chain([Page::AddAccount])
        .chain(projects.map(|p| Page::Project(p.id.clone())))
        .chain([Page::Factory])
        .chain(Automation::ALL.into_iter().map(Page::Automation))
        .chain([Page::Away, Page::Slack, Page::Microsoft, Page::GithubLinear])
        .collect()
}

impl Page {
    pub fn section(&self) -> Section {
        match self {
            Page::General | Page::Presets | Page::Shortcuts => Section::Orion,
            Page::Account(_) | Page::Harness(_) | Page::AddAccount => Section::Accounts,
            Page::Project(_) => Section::Projects,
            Page::Factory | Page::Automation(_) => Section::Factory,
            Page::Away | Page::Slack | Page::Microsoft | Page::GithubLinear => Section::Connections,
        }
    }

    /// What the menu calls it: an account by its nickname, else its email.
    pub fn name(&self, app: &App, cfg: &Config) -> String {
        match self {
            Page::General => "General".into(),
            Page::Presets => "Presets".into(),
            Page::Shortcuts => "Shortcuts".into(),
            Page::Account(id) => {
                let nickname = claude_accounts::current_name(cfg, id);
                match nickname.is_empty() {
                    true => {
                        email_of(cfg, id).unwrap_or_else(|| claude_accounts::DEFAULT_NAME.into())
                    }
                    false => nickname,
                }
            }
            Page::Harness(id) => cfg.effective_harness_by_id(id).display_label().to_string(),
            Page::AddAccount => "+ Add account".into(),
            Page::Project(id) => project(app, id).map_or_else(String::new, |(name, _)| name),
            Page::Factory => "Limits and account".into(),
            Page::Automation(which) => which.name().into(),
            Page::Away => "Away and phone".into(),
            Page::Slack => "Slack".into(),
            Page::Microsoft => "Microsoft 365".into(),
            Page::GithubLinear => "GitHub and Linear".into(),
        }
    }

    /// The page's heading and the dim words after it: an account's whole
    /// email and its nickname, a project's folder, what an automation is
    /// doing.
    pub fn heading(&self, app: &App, cfg: &Config) -> (String, String) {
        let name = self.name(app, cfg);
        match self {
            Page::Account(id) => match email_of(cfg, id) {
                Some(email) if email != name => (email, name),
                _ => (name, String::new()),
            },
            Page::AddAccount => ("Add a Claude account".into(), String::new()),
            Page::Project(id) => {
                let path = project(app, id).map_or_else(String::new, |(_, repo)| {
                    crate::paths_util::tilde(&repo, orion_core::env::home_dir().as_deref())
                });
                (name, path)
            }
            Page::Factory => {
                let running = crate::automations::running(app);
                let cap = app.automations.settings.cap();
                (name, format!("{running} of at most {cap} running"))
            }
            Page::Automation(which) => (name, live_state(app, *which)),
            _ => (name, String::new()),
        }
    }

    /// What the menu says at the line's right end: whether it is on, or
    /// connected. Nothing for an account in use, that being the normal
    /// state, but the one background work is set to.
    pub fn state(&self, app: &App, cfg: &Config) -> &'static str {
        let on_off = |on: bool| if on { "on" } else { "off" };
        let connected = |yes: bool| if yes { "connected" } else { "not set up" };
        match self {
            Page::Account(id) => {
                if !cfg.effective_harness_by_id(id).enabled {
                    "off"
                } else if matches!(sign_in(cfg, id), Some(SignIn::Out)) {
                    "signed out"
                } else if crate::automations::account::chosen(cfg).is_some_and(|e| e.id == *id) {
                    "background"
                } else {
                    ""
                }
            }
            Page::Harness(id) => on_off(cfg.effective_harness_by_id(id).enabled),
            Page::Automation(which) => on_off(app.automations.is_on(*which)),
            Page::Slack => connected(app.slack_status.configured),
            Page::Microsoft => connected(app.microsoft.connected(&cfg.microsoft)),
            _ => "",
        }
    }

    /// The page's tabs; empty for a page that is one list.
    pub fn tabs(&self) -> Vec<String> {
        match self {
            Page::Presets => vec!["Used by orion".into(), "Yours".into()],
            Page::Shortcuts => shortcut_groups().into_iter().map(tab_title).collect(),
            _ => Vec::new(),
        }
    }
}

/// What a row changes: what the cursor is kept by, and what Enter acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Set {
    /// A declared setting (`config::SettingSpec`): orion's own, or the
    /// project's whose page it is on.
    Kind(SettingKind),
    /// An account's row, or another agent's, on its own page.
    Field(HarnessField),
    SignedIn,
    Nickname,
    Links,
    Letter,
    Colour,
    Folder,
    /// Take the account off the list, or sign the main one out.
    Remove,
    /// The installer of something the page names that this Mac hasn't got.
    Install(Missing),
    /// The new account's email.
    Email,
    /// Have orion write **What it is** again.
    Rewrite,
    Cap,
    BackgroundAccount,
    LocalE2e,
    /// A row of the automation whose page it is on.
    Automation(SettingRow),
    /// The preset at this index of the stored list.
    Preset(usize),
    NewPreset,
    /// The action at this index of `keymap::ACTIONS`.
    Shortcut(usize),
    Disconnect(Connection),
    ResetAll,
}

/// What [`Set::Install`] installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    /// The page's agent's own program.
    Cli,
    /// The browser the account's links open in.
    Browser,
    /// The app **Open files in** names.
    Editor,
}

/// How a row reads, and so what Enter does to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// On or off: Enter flips it.
    Switch(bool),
    /// One of a list: Enter opens the list.
    Pick(String),
    /// Typed: Enter opens the line.
    Text(String),
    /// Something to do, with how it stands now.
    Act(String),
    /// Only to be read.
    Fact(String),
}

/// One row of a page.
#[derive(Debug, Clone)]
pub struct Row {
    pub set: Set,
    pub label: String,
    pub value: Value,
    /// The line under the page while the cursor is on it.
    pub explain: String,
    /// What Enter does, for the keys.
    pub verb: &'static str,
    /// More words a search finds it by.
    pub also: &'static str,
    /// Whether it is as orion has it until told otherwise, drawn dim.
    pub untouched: bool,
}

impl Row {
    fn new(set: Set, label: impl Into<String>, value: Value, explain: impl Into<String>) -> Self {
        let verb = match &value {
            Value::Switch(true) => "turn off",
            Value::Switch(false) => "turn on",
            Value::Pick(_) => "choose",
            Value::Text(_) => "edit",
            Value::Act(_) => "do it",
            Value::Fact(_) => "",
        };
        Self {
            set,
            label: label.into(),
            value,
            explain: explain.into(),
            verb,
            also: "",
            untouched: false,
        }
    }

    fn verb(mut self, verb: &'static str) -> Self {
        self.verb = verb;
        self
    }

    fn also(mut self, words: &'static str) -> Self {
        self.also = words;
        self
    }

    /// Whether the row is one that takes something away.
    pub fn destructive(&self) -> bool {
        matches!(self.set, Set::Remove | Set::Disconnect(_) | Set::ResetAll)
    }
}

/// A page top to bottom.
#[derive(Debug, Clone)]
pub enum Item {
    Heading(String),
    /// A warning, on as many lines as it takes.
    Note(String),
    Row(Row),
}

/// The rows alone, in order: what the cursor walks.
pub fn rows(items: Vec<Item>) -> Vec<Row> {
    items
        .into_iter()
        .filter_map(|item| match item {
            Item::Row(row) => Some(row),
            _ => None,
        })
        .collect()
}

/// What `page` holds, on its tab `tab`.
pub fn items(app: &App, cfg: &Config, page: &Page, tab: usize) -> Vec<Item> {
    match page {
        Page::General => general(app, cfg),
        Page::Presets => presets(app, tab),
        Page::Shortcuts => shortcuts(app, tab),
        Page::Account(id) => account(cfg, id),
        Page::Harness(id) => {
            let mut items = install(cfg, page, Missing::Cli);
            items.extend(agent(cfg, id));
            items
        }
        Page::AddAccount => add_account(cfg),
        Page::Project(id) => project(app, id)
            .map(|(_, repo)| project_rows(app, cfg, &repo))
            .unwrap_or_default(),
        Page::Factory => factory(app, cfg),
        Page::Automation(which) => automation(app, *which),
        Page::Away => declared(app, cfg, config::AWAY_SETTINGS),
        Page::Slack => {
            let mut items = declared(app, cfg, config::SLACK_SETTINGS);
            if app.slack_status.configured {
                items.push(Item::Row(
                    Row::new(
                        Set::Disconnect(Connection::Slack),
                        "Disconnect",
                        Value::Act(String::new()),
                        "Forgets the three tokens; nothing from Slack shows in Needs you after",
                    )
                    .verb("disconnect")
                    .also("remove sign out"),
                ));
            }
            items
        }
        Page::Microsoft => {
            let mut items = declared(app, cfg, config::MICROSOFT_SETTINGS);
            items.extend(microsoft_way_out(app, cfg));
            items
        }
        Page::GithubLinear => declared(app, cfg, config::GITHUB_LINEAR_SETTINGS),
    }
}

/// A project's name and folder, while it is still open.
pub fn project(app: &App, id: &ProjectId) -> Option<(String, std::path::PathBuf)> {
    app.tree
        .projects
        .iter()
        .find(|p| p.id == *id)
        .map(|p| (p.name.clone(), p.repo_path.clone()))
}

fn sign_in(cfg: &Config, id: &str) -> Option<SignIn> {
    let record = claude_accounts::record_of(&cfg.effective_harness_by_id(id))?;
    claude_accounts::state_of(&record)
}

pub fn email_of(cfg: &Config, id: &str) -> Option<String> {
    claude_accounts::email_of(&cfg.effective_harness_by_id(id))
}

// ---- the declared settings ----

/// `specs` under their headings, each row as it reads now.
fn declared(app: &App, cfg: &Config, specs: &[SettingSpec]) -> Vec<Item> {
    let mut out = Vec::new();
    let mut under = "";
    for spec in specs {
        if spec.group != under {
            under = spec.group;
            out.push(Item::Heading(under.into()));
        }
        out.push(Item::Row(declared_row(app, cfg, spec)));
        if spec.kind == SettingKind::OutsideEditor {
            out.extend(install(cfg, &Page::General, Missing::Editor));
        }
    }
    out
}

/// One of orion's own settings, or a connection's.
fn declared_row(app: &App, cfg: &Config, spec: &SettingSpec) -> Row {
    let kind = spec.kind;
    let shown = cfg.value_label(kind);
    let row = |value| {
        Row::new(
            Set::Kind(kind),
            spec.label,
            value,
            config::setting_hint(spec),
        )
    };
    match kind {
        SettingKind::Connection(connection) => {
            let (state, up) = match connection {
                Connection::Slack => (
                    crate::phone::status_label(&app.slack_status),
                    app.slack_status.configured,
                ),
                Connection::Microsoft => (
                    crate::microsoft::status(app, &cfg.microsoft),
                    app.microsoft.connected(&cfg.microsoft),
                ),
            };
            match connection {
                // One account, and its way out is a row of its own.
                Connection::Microsoft if up => row(Value::Fact(state)),
                _ => row(Value::Act(state)).verb(if up { "connect again" } else { "connect" }),
            }
            .also("sign in token")
        }
        SettingKind::Away(AwayField::ByHand) => {
            row(Value::Act(shown)).verb("away until your next key")
        }
        kind if kind.is_toggle() => row(Value::Switch(shown != "off")),
        kind if kind.is_text() => row(Value::Text(cfg.text_value(kind))),
        _ => row(Value::Pick(shown)).also(match kind {
            SettingKind::DoneSound | SettingKind::FeedbackSound => "sound",
            SettingKind::OutsideEditor => "editor",
            SettingKind::Theme => "colour color",
            SettingKind::QuickPromptKind => "default account agent",
            _ => "",
        }),
    }
}

fn general(app: &App, cfg: &Config) -> Vec<Item> {
    let mut items = declared(app, cfg, config::GENERAL_SETTINGS);
    items.push(Item::Heading("Start over".into()));
    items.push(Item::Row(
        Row::new(
            Set::ResetAll,
            "Reset all settings",
            Value::Act(String::new()),
            "Puts every setting and shortcut back to its default",
        )
        .verb("reset")
        .also("default"),
    ));
    items
}

fn project_rows(app: &App, cfg: &Config, repo: &Path) -> Vec<Item> {
    let own = cfg.project(repo);
    let mut out = Vec::new();
    for spec in config::PROJECT_SETTINGS {
        let kind = spec.kind;
        let value = match kind {
            SettingKind::About => Value::Text(crate::projects::label(app, cfg, repo)),
            SettingKind::BaseBranch if own.base_branch.trim().is_empty() => {
                Value::Text(config::auto_base_label(repo))
            }
            SettingKind::BaseBranch => Value::Text(own.base_branch.clone()),
            SettingKind::LinearKey => Value::Act(crate::linear::key_status(app, repo)),
            SettingKind::TakeawaysLink => Value::Switch(own.takeaways),
            SettingKind::Knowledge => Value::Switch(cfg.knowledge_on(repo)),
            _ => Value::Pick(own.value_label(kind)),
        };
        let mut row = Row::new(
            Set::Kind(kind),
            spec.label,
            value,
            config::setting_hint(spec),
        );
        row.untouched = own.is_default(kind);
        out.push(Item::Row(match kind {
            SettingKind::LinearKey => row.verb("test it"),
            SettingKind::WorktreeContainers => row.also("docker containers"),
            _ => row,
        }));
        if kind == SettingKind::About {
            out.push(Item::Row(
                Row::new(
                    Set::Rewrite,
                    "Write it again",
                    Value::Act(String::new()),
                    "Orion writes the line above again, from the README and recent pull requests",
                )
                .verb("write it"),
            ));
        }
    }
    out
}

// ---- accounts ----

fn account(cfg: &Config, id: &str) -> Vec<Item> {
    let entry = cfg.effective_harness_by_id(id);
    let page = Page::Account(id.to_string());
    let email = email_of(cfg, id);
    let signed_in = match (&email, sign_in(cfg, id)) {
        (Some(email), _) => email.clone(),
        (None, Some(_)) => "not signed in".into(),
        (None, None) => "checking…".into(),
    };
    let mut out = vec![Item::Row(
        Row::new(
            Set::SignedIn,
            "Signed in as",
            Value::Act(signed_in),
            "Enter signs it in again, or in as someone else; its sessions stay either way",
        )
        .verb(if email.is_some() {
            "sign in again"
        } else {
            "sign in"
        })
        .also("email login log in"),
    )];
    let shared = claude_accounts::same_account_groups(&cfg.harness_registry());
    let twins = shared.iter().filter(|(theirs, _)| {
        email
            .as_ref()
            .is_some_and(|ours| ours.eq_ignore_ascii_case(theirs))
    });
    out.extend(twins.map(|(email, dirs)| {
        let lines = claude_accounts::same_account_warning(email, dirs);
        let lines: Vec<&str> = lines.iter().map(|line| line.trim()).collect();
        Item::Note(lines.join(" "))
    }));
    out.extend(install(cfg, &page, Missing::Cli));
    out.push(Item::Row(
        Row::new(
            Set::Nickname,
            "Nickname",
            Value::Text(claude_accounts::current_name(cfg, id)),
            "Optional. Cards, rows and this menu say it in place of the email",
        )
        .also("name rename"),
    ));
    out.push(Item::Row(
        Row::new(
            Set::Links,
            "Links open in",
            Value::Pick(crate::open_url::label(cfg.link_browser(id)).replacen(
                crate::open_url::DEFAULT,
                DEFAULT_BROWSER,
                usize::from(cfg.link_browser(id).is_none()),
            )),
            "The browser, and the profile in it, that links from this account's sessions open in",
        )
        .also("browser profile safari chrome firefox"),
    ));
    out.extend(install(cfg, &page, Missing::Browser));
    out.push(Item::Heading("New agents".into()));
    out.extend(agent(cfg, id));
    if let Some(tag) = claude_accounts::tag_of(id) {
        out.push(Item::Heading("Badge".into()));
        out.push(Item::Row(
            Row::new(
                Set::Letter,
                "Letter",
                Value::Text(tag.mark.clone()),
                "The letter, or any one character, on its badge beside every session it runs (empty = orion picks)",
            )
            .also("badge chip icon"),
        ));
        out.push(Item::Row(
            Row::new(
                Set::Colour,
                "Colour",
                Value::Pick(tint_name(tag.tint).into()),
                "The colour of the badge",
            )
            .also("color badge chip"),
        ));
    }
    out.push(Item::Heading("Account".into()));
    let dir =
        claude_accounts::dir_of(&entry).map_or_else(|| "?".into(), |d| claude_accounts::tilde(&d));
    let by_hand = !cfg.is_extra_account(id) && orion_core::harness::builtin(id).is_none();
    out.push(Item::Row(Row::new(
        Set::Folder,
        "Folder",
        Value::Fact(dir),
        match by_hand {
            true => format!(
                "Where Claude Code keeps its login, settings and history. It is config.json's harnesses entry {id}: edit the file to remove it"
            ),
            false => "Where Claude Code keeps its login, settings and history".into(),
        },
    )));
    if cfg.is_extra_account(id) {
        out.push(Item::Row(
            Row::new(
                Set::Remove,
                "Remove account",
                Value::Act(String::new()),
                "Signs it out and takes it off the list. Its history stays on this Mac",
            )
            .verb("remove")
            .also("delete sign out log out"),
        ));
    } else if email.is_some() {
        out.push(Item::Row(
            Row::new(
                Set::Remove,
                "Sign out",
                Value::Act(String::new()),
                "Signs it out of Claude Code. It stays on the list",
            )
            .verb("sign out")
            .also("log out remove"),
        ));
    }
    out
}

/// What an account with no browser of its own reads as.
pub const DEFAULT_BROWSER: &str = "Default browser";

/// The badge tints' names, in `theme::ACCOUNT_TINTS`' order.
pub fn tint_name(tint: usize) -> &'static str {
    let names = crate::theme::ACCOUNT_TINT_NAMES;
    names[tint % names.len()]
}

/// The rows every agent has: on or off, and what new ones start with.
fn agent(cfg: &Config, id: &str) -> Vec<Item> {
    cfg.agent_fields(id)
        .iter()
        .map(|field| {
            let shown = cfg.agent_value(id, *field);
            let value = match field {
                HarnessField::Enabled => Value::Switch(shown == "on"),
                _ if cfg.agent_choices(id, *field).is_empty() => Value::Fact(shown),
                _ => Value::Pick(shown),
            };
            Item::Row(Row::new(
                Set::Field(*field),
                field.label(),
                value,
                cfg.agent_hint(id, *field),
            ))
        })
        .collect()
}

fn add_account(cfg: &Config) -> Vec<Item> {
    let from = claude_accounts::default_dir(cfg)
        .map_or_else(|| "~/.claude".into(), |d| claude_accounts::tilde(&d));
    let mut out = vec![Item::Row(
        Row::new(
            Set::Email,
            "Email",
            Value::Text(String::new()),
            format!(
                "The email you use for Claude; the sign-in opens straight away. Left empty, you choose it in the browser. It shares {from}'s CLAUDE.md, settings and skills, with a login and history of its own"
            ),
        )
        .verb("type it")
        .also("new account claude"),
    )];
    out.extend(cfg.left_out_accounts().into_iter().map(Item::Note));
    out
}

/// The row that installs what `page` names and this Mac hasn't got; nothing
/// when it is here, or orion knows no installer for it.
fn install(cfg: &Config, page: &Page, missing: Missing) -> Vec<Item> {
    let Some(plan) = plan(cfg, page, missing, Tools::here) else {
        return Vec::new();
    };
    let row = Row::new(
        Set::Install(missing),
        format!("Install {}", plan.program),
        Value::Act("not installed".into()),
        plan.question(),
    )
    .verb("install");
    vec![Item::Row(row)]
}

/// How to install the `missing` thing `page` names, when it is. A page is
/// drawn over and over, so PATH is searched for `tools` only then.
pub fn plan(
    cfg: &Config,
    page: &Page,
    missing: Missing,
    tools: impl FnOnce() -> Tools,
) -> Option<Plan> {
    match (missing, page) {
        (Missing::Cli, Page::Account(id) | Page::Harness(id)) => {
            let program = cfg.effective_harness_by_id(id).program;
            (!config::program_installed(&program))
                .then(|| tools().agent_plan(&program))
                .flatten()
        }
        (Missing::Browser, Page::Account(id)) => {
            let app = &cfg.link_browser(id)?.app;
            (crate::open_url::installed(app) == Some(false))
                .then(|| tools().browser_plan(app))
                .flatten()
        }
        (Missing::Editor, Page::General) => {
            let word = cfg.outside_editor.trim();
            // `auto` names no app.
            (!word.eq_ignore_ascii_case(crate::outside_editor::AUTO)
                && !crate::install::installed(word))
            .then(|| tools().app_plan(word))
            .flatten()
        }
        _ => None,
    }
}

// ---- presets and shortcuts ----

fn presets(app: &App, tab: usize) -> Vec<Item> {
    let presets = crate::agent_presets::load_seeded();
    if tab == 0 {
        return SystemPreset::ALL
            .iter()
            .filter_map(|which| {
                let at = presets.iter().position(|p| p.system == Some(*which))?;
                Some(Item::Row(system_preset(app, at, &presets[at], *which)))
            })
            .collect();
    }
    let yours = presets
        .iter()
        .enumerate()
        .filter(|(_, p)| p.system.is_none())
        .map(|(at, preset)| Item::Row(your_preset(at, preset)));
    let new = Row::new(
        Set::NewPreset,
        "+ New preset",
        Value::Act(String::new()),
        "A launch you make often, saved: where it runs, its model and effort, and the text that goes with your task",
    )
    .verb("new preset");
    yours.chain([Item::Row(new)]).collect()
}

fn system_preset(app: &App, at: usize, preset: &AgentPreset, which: SystemPreset) -> Row {
    let mut reads = crate::hints::expand(which.purpose(), &app.keymap);
    if preset.has_text() {
        reads.push_str(" · your text");
    }
    let text = match preset.has_text() {
        true => "Its text is yours; editing it, you can put orion's back",
        false => "Its text is orion's",
    };
    Row::new(
        Set::Preset(at),
        &preset.name,
        Value::Fact(reads),
        format!(
            "{}. Runs on {}. {text}",
            explain_purpose(which),
            preset.spec_label()
        ),
    )
    .verb("edit")
}

fn your_preset(at: usize, preset: &AgentPreset) -> Row {
    let mut reads = preset.spec_label();
    if preset.skip_task {
        reads.push_str(" · no task");
    }
    let sends = match preset.has_text() {
        true => excerpt(&preset.text),
        false => "your task alone".into(),
    };
    Row::new(
        Set::Preset(at),
        &preset.name,
        Value::Fact(reads),
        format!("Sends: {sends}"),
    )
    .verb("edit")
}

/// The start of a preset's text on one line.
fn excerpt(text: &str) -> String {
    const LONGEST: usize = 160;
    let words: Vec<&str> = text.split_whitespace().take(LONGEST).collect();
    crate::ui::truncate(&words.join(" "), LONGEST)
}

fn explain_purpose(which: SystemPreset) -> &'static str {
    match which {
        SystemPreset::PrAutofix => "What orion's autofix agent is told when a PR of yours breaks",
        SystemPreset::LinearTicket => "What every {linear} launch sends, its issues filled in",
        SystemPreset::WeekReview => "The rules your week in review ({automations}) is written by",
        SystemPreset::BugFixer => {
            "What the bug fixer tells the agent it starts on a labelled Linear bug"
        }
        SystemPreset::FeatureBuilder => {
            "What the feature builder tells the agent it starts on a labelled Linear feature"
        }
        SystemPreset::MeetingTakeaways => {
            "How meeting takeaways are pulled from a Teams transcript"
        }
        SystemPreset::BlueSky => "What the blue sky builder tells the agent it starts on an idea",
    }
}

/// The keymap's groups, each once, in its order.
fn shortcut_groups() -> Vec<&'static str> {
    let mut groups: Vec<&str> = Vec::new();
    for spec in crate::keymap::ACTIONS {
        if !groups.contains(&spec.group) {
            groups.push(spec.group);
        }
    }
    groups
}

/// `PROJECTS & WORKTREES` as a tab: `Projects`.
fn tab_title(group: &str) -> String {
    let word = group.split_whitespace().next().unwrap_or(group);
    let mut chars = word.chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string());
    first.unwrap_or_default() + &chars.as_str().to_lowercase()
}

fn shortcuts(app: &App, tab: usize) -> Vec<Item> {
    let group = shortcut_groups().get(tab).copied().unwrap_or_default();
    crate::keymap::ACTIONS
        .iter()
        .enumerate()
        .filter(|(_, spec)| spec.group == group)
        .map(|(at, spec)| {
            let chords = Value::Fact(app.keymap.display_at(at));
            Item::Row(Row::new(Set::Shortcut(at), spec.label, chords, spec.hint))
        })
        .collect()
}

// ---- the factory ----

fn factory(app: &App, cfg: &Config) -> Vec<Item> {
    let settings = &app.automations.settings;
    let cap = settings.cap();
    let account = crate::automations::account::shown(app, cfg);
    let row = |set, label: &str, shown: String, explain: String| {
        Item::Row(Row::new(set, label, Value::Pick(shown), explain))
    };
    vec![
        row(
            Set::Cap,
            "Agents working at once",
            cap.to_string(),
            format!("At most {cap} agents work at the same time, all automations together; the PR fixer stands outside it and never waits for a place. One waiting on you holds no place, and nothing caps what waits on you."),
        ),
        row(
            Set::BackgroundAccount,
            "Background account",
            account,
            "Where background work starts: the bug fixer, feature builder, blue sky, week in review, meeting takeaways and what is learned from merged PRs. At its usage limit the others take over in the order the menu lists them. The PR fixer isn't on it: each fix runs on its branch's account".into(),
        ),
        row(
            Set::LocalE2e,
            "E2E tests on this machine",
            settings.local_e2e.label().into(),
            "Whether automation agents run end-to-end tests here. Never leaves them to CI on the pull request, so several agents can't grind the machine down at once; the rule is added to every agent's prompt".into(),
        ),
    ]
}

fn automation(app: &App, which: Automation) -> Vec<Item> {
    let settings = &app.automations.settings;
    let own = settings.of(which);
    which
        .settings()
        .iter()
        .map(|row| {
            let (value, explain) = match row {
                SettingRow::On => (
                    Value::Switch(app.automations.is_on(which)),
                    which.description().to_string(),
                ),
                SettingRow::Labels => (
                    Value::Act(
                        crate::automations::linear_builder::labels_of(settings, which).join(" · "),
                    ),
                    "A ticket assigned to you with any of these labels is picked up. Enter picks them from your Linear workspace".into(),
                ),
                SettingRow::When => (
                    Value::Text(automation_text(app, which, *row)),
                    "When it runs: a day and a time, like Fri 08:30".into(),
                ),
                SettingRow::Whose => (
                    Value::Pick(own.whose.label().into()),
                    "Whose work it covers: just yours, or the whole team's".into(),
                ),
                SettingRow::Preset => {
                    let preset = crate::automations::preset_of(settings, which);
                    (
                        Value::Pick(format!("{} · {}", preset.name, preset.spec_label())),
                        match which {
                            Automation::PrFixer => "What the agent is told. It runs on the account of the last session on the PR's branch. The text is edited on the Presets page",
                            _ => "What the agent is told, and what it runs on. The text is edited on the Presets page",
                        }
                        .into(),
                    )
                }
                SettingRow::ExtraSteer => (
                    Value::Text(own.extra_steer.clone()),
                    format!(
                        "A line added after every prompt {} sends, as Extra steer: …",
                        which.name()
                    ),
                ),
            };
            let made = Row::new(Set::Automation(*row), row.label(), value, explain);
            Item::Row(match row {
                SettingRow::Labels => made.verb("pick from Linear"),
                _ => made,
            })
        })
        .collect()
}

/// A typed row of `which`'s as it stands.
pub fn automation_text(app: &App, which: Automation, row: SettingRow) -> String {
    match row {
        SettingRow::ExtraSteer => app.automations.settings.of(which).extra_steer,
        _ => app
            .automations
            .runner(which)
            .and_then(|r| r.text_of(app, row))
            .unwrap_or_default(),
    }
}

/// What an automation is doing, and how many of its sessions are at work.
fn live_state(app: &App, which: Automation) -> String {
    let panel = crate::automations::Engine::panel(app, which);
    let running = crate::automations::running_of(app, which);
    if !app.automations.is_on(which) || running == 0 {
        return panel.state;
    }
    format!("{} · running {running}", panel.state)
}

// ---- connections ----

/// The row that undoes the Microsoft 365 sign-in, a step at a time: signed
/// in it signs out, and then there are the app's IDs to forget.
fn microsoft_way_out(app: &App, cfg: &Config) -> Option<Item> {
    use crate::microsoft::WayOut;
    let (label, explain, verb) = match crate::microsoft::way_out(app, &cfg.microsoft)? {
        WayOut::SignOut => (
            "Sign out",
            "Meetings and takeaways stop until you sign in again",
            "sign out",
        ),
        WayOut::Stop => (
            "Stop signing in",
            "Gives up on the sign-in under way",
            "stop",
        ),
        WayOut::ForgetApp => (
            "Forget the app's IDs",
            "Clears your organisation's client and tenant IDs; connecting asks for them again",
            "forget them",
        ),
    };
    Some(Item::Row(
        Row::new(
            Set::Disconnect(Connection::Microsoft),
            label,
            Value::Act(String::new()),
            explain,
        )
        .verb(verb)
        .also("disconnect remove"),
    ))
}
