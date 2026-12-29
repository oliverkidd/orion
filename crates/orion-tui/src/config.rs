//! TUI user settings, read from the same two layers the daemon reads —
//! `paths::config_path()` with `paths::config_local_path()` over it, see
//! `orion_core::settings` (each side deserializes only its own fields;
//! serde ignores the rest). Loaded fresh at each use so edits apply without
//! restarting the TUI. A missing file or unknown fields fall back to
//! defaults; a value this build can't read costs only its own key, which is
//! logged and left as stored.
//!
//! Settings is the writer: it patches known keys and leaves
//! any other JSON fields (including future daemon keys) untouched, and a
//! key `config.local.json` holds is written back there, never into the
//! portable file.

use crate::agent_presets::AgentPreset;
use orion_core::compose::{WorktreeContainers, WORKTREE_CONTAINERS};
use orion_core::harness::HarnessDescriptor;
use orion_core::AgentKind;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Values Settings lists for `done_sound` (what rings
/// when a turn nobody watched reaches FINISHED) and `feedback_sound` (what
/// rings when one stops at NEEDS FEEDBACK, or dies mid-turn). `off` is
/// silence, `bell` the terminal BEL
/// (the one sound that reaches the local terminal over `orion ssh` — but
/// silent in Ghostty out of the box, whose `bell-features` default to
/// `no-audio`), the rest are macOS system sounds in `/System/Library/Sounds`,
/// played with `afplay`; see [`Config::done_sound`] for where a name falls
/// back to the bell. Hand-edited configs can name any sound in that folder.
pub const SOUNDS: &[&str] = &[
    "off",
    "bell",
    "Glass",
    "Ping",
    "Pop",
    "Hero",
    "Purr",
    "Tink",
    "Submarine",
    "Funk",
    "Blow",
    "Bottle",
    "Frog",
    "Morse",
    "Sosumi",
    "Basso",
];

/// Where the macOS system sounds live; `<name>.aiff` inside it.
const MACOS_SOUNDS_DIR: &str = "/System/Library/Sounds";

pub use orion_core::harness::DEFAULT_CHOICE;

/// What the overlay shows for a project's empty **Base branch**, followed
/// by the branch it comes to ([`auto_base_label`]). Display only — the file
/// holds nothing, never this word.
pub const AUTO_CHOICE: &str = "auto";

/// Keys of a project's entry nothing reads any more: `⌘⇧S` finds the apps
/// to start in the checkout, and **Open app** the port. Dropped as the
/// file loads, so the next save takes them out of it.
const DEAD_PROJECT_KEYS: [&str; 2] = ["run_command", "open_command"];

// The static model/effort lists live in the core registry table now
// ([`orion_core::harness::builtin`]); what the pickers show is built
// below from the effective descriptor, so a `harnesses` override renames
// the rows everywhere at once. Claude's models still come from
// `claude_catalogue.rs` at runtime — CONFIG.JSON's `claude_models`, else
// Claude Code's own `availableModels`, else the aliases — and Cursor's
// from its catalogue (a seed plus a cached `cursor-agent --list-models`).

/// The `quick_prompt_kind` choices: every built-in harness id, by the name
/// the config file stores. Derived from the registry table rather than
/// spelled out, so a new built-in joins the cycle without a second edit.
pub fn agent_kind_names() -> Vec<String> {
    orion_core::harness::builtins()
        .iter()
        .map(|descriptor| descriptor.id.clone())
        .collect()
}

/// The model rows for a harness: [`DEFAULT_CHOICE`] first ("don't pass the
/// flag — let the CLI pick", what the daemon sees as None), then the
/// runtime catalogue (Claude/Cursor, already headed) or the descriptor's
/// static list.
pub fn model_choices(kind: AgentKind, custom: Option<&str>) -> Vec<String> {
    model_choices_in(&describe(kind, custom))
}

/// How a model id is shown in Accounts and the pickers: Claude family
/// aliases are the CLI's "latest of that family" names, so the row says so.
pub fn model_row_label(
    model: &str,
    catalog: Option<orion_core::harness::HarnessCatalog>,
) -> String {
    if catalog == Some(orion_core::harness::HarnessCatalog::Claude)
        && matches!(model, "opus" | "sonnet" | "haiku" | "fable")
    {
        format!("{model} · latest")
    } else {
        model.to_string()
    }
}

/// [`model_choices`] against an explicit descriptor, for callers that
/// already resolved one (Settings, the launch sites).
pub fn model_choices_in(descriptor: &orion_core::harness::HarnessDescriptor) -> Vec<String> {
    use orion_core::harness::HarnessCatalog;
    let runtime = match descriptor.model.catalog {
        Some(HarnessCatalog::Claude) => Some(crate::claude_catalogue::models()),
        Some(HarnessCatalog::Cursor) => Some(crate::cursor_catalogue::models()),
        // The descriptor's list stands until a `codex debug models` lands.
        Some(HarnessCatalog::Codex) => crate::codex_catalogue::models(),
        None => None,
    };
    match runtime {
        Some(list) => list.iter().map(|s| s.to_string()).collect(),
        None => headed(
            descriptor
                .model
                .models
                .iter()
                .map(|entry| entry.id.clone())
                .collect(),
        ),
    }
}

/// Effort rows for a harness given its chosen model (None or "default" =
/// the CLI's pick). Empty — no Effort row, no effort submenu — while the
/// harness offers no effort. Cursor's list follows the family (`-fast`
/// variants ride in the effort, `high-fast`); any other harness takes its
/// static list with any model.
pub fn effort_choices(kind: AgentKind, model: Option<&str>, custom: Option<&str>) -> Vec<String> {
    effort_choices_in(&describe(kind, custom), model)
}

/// [`effort_choices`] against an explicit descriptor, for callers that
/// already resolved one (Settings, the launch sites).
pub fn effort_choices_in(
    descriptor: &orion_core::harness::HarnessDescriptor,
    model: Option<&str>,
) -> Vec<String> {
    if !descriptor.effort.offered {
        return Vec::new();
    }
    if descriptor.model.catalog == Some(orion_core::harness::HarnessCatalog::Cursor) {
        return crate::cursor_catalogue::efforts(model)
            .iter()
            .map(|s| s.to_string())
            .collect();
    }
    headed(descriptor.effort.efforts.clone())
}

/// [`DEFAULT_CHOICE`] heading a choice list, without doubling a default
/// the source already carries.
fn headed(rest: Vec<String>) -> Vec<String> {
    headed_by(DEFAULT_CHOICE, rest)
}

/// `rest` behind `head` — the "follow the default" a row starts on — with
/// any `default` row of its own dropped, so the default is said once.
fn headed_by(head: &str, mut rest: Vec<String>) -> Vec<String> {
    rest.retain(|choice| !choice.eq_ignore_ascii_case(DEFAULT_CHOICE));
    rest.insert(0, head.to_string());
    rest
}

/// A blank row value as `label`, anything else as itself.
fn blank_as(value: &str, label: &str) -> String {
    match value.trim() {
        "" => label.into(),
        value => value.into(),
    }
}

/// `value` trimmed, while it is set and one of `choices`.
fn picked(value: &str, choices: &[String]) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && fits(value, choices)).then(|| value.to_string())
}

/// Whether `value` is one of `choices`, case-insensitively and trimmed —
/// how a form decides a saved or cycled choice still has a row.
pub(crate) fn fits(value: &str, choices: &[impl AsRef<str>]) -> bool {
    choices
        .iter()
        .any(|c| c.as_ref().eq_ignore_ascii_case(value.trim()))
}

/// The Claude accounts in `all` that orion would launch: on, and with
/// nothing wrong with their row.
fn claude_accounts_on(all: &[HarnessDescriptor]) -> Vec<&HarnessDescriptor> {
    orion_core::harness::usable(all)
        .into_iter()
        .filter(|entry| entry.is_claude_account())
        .collect()
}

/// Step `current` through `choices`, wrapping around; a value off the list
/// (matched ignoring case) counts as the first.
pub(crate) fn cycle_owned(current: &str, choices: &[String], delta: i32) -> String {
    let at = choices
        .iter()
        .position(|c| c.eq_ignore_ascii_case(current.trim()))
        .unwrap_or(0) as i32;
    match choices.len() as i32 {
        0 => current.to_string(),
        n => choices[(at + delta).rem_euclid(n) as usize].clone(),
    }
}

/// The effort to launch with, given the harness, its model and the picked
/// effort. Most harnesses pass through. A composing harness (Cursor's
/// family-suffix shape: `--model <family>-<effort>`) fits instead: no
/// family → None; an effort the family ships → itself; anything else
/// ("default", unset, a suffix the family lacks) → None when the bare
/// family id exists, otherwise the family's fallback — most families have
/// no bare id, and a bare `--model claude-fable-5` is refused at spawn.
pub fn fit_effort(
    kind: AgentKind,
    model: Option<&str>,
    effort: Option<String>,
    custom: Option<&str>,
) -> Option<String> {
    fit_effort_in(&describe(kind, custom), model, effort)
}

/// [`fit_effort`] against an explicit descriptor, for callers that
/// already resolved one (Settings, the launch sites).
pub fn fit_effort_in(
    descriptor: &orion_core::harness::HarnessDescriptor,
    model: Option<&str>,
    effort: Option<String>,
) -> Option<String> {
    if !descriptor.compose_model_effort {
        return effort;
    }
    let family = model
        .map(str::trim)
        .filter(|m| !m.eq_ignore_ascii_case(DEFAULT_CHOICE))?;
    if descriptor.model.catalog == Some(orion_core::harness::HarnessCatalog::Cursor) {
        let choices = crate::cursor_catalogue::efforts(Some(family));
        if choices.is_empty() {
            return None;
        }
        let picked = effort
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| e != DEFAULT_CHOICE);
        return match picked {
            Some(e) if fits(&e, choices) => Some(e),
            _ if choices[0] == DEFAULT_CHOICE => None,
            _ => crate::cursor_catalogue::fallback_effort(family).map(String::from),
        };
    }
    if descriptor.effort.efforts.is_empty() {
        return None;
    }
    let picked = effort
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| e != DEFAULT_CHOICE);
    match picked {
        Some(e) if fits(&e, &descriptor.effort.efforts) => Some(e),
        _ => static_fallback_effort(&descriptor.effort.efforts).map(String::from),
    }
}

/// The default effort new sessions on `descriptor` launch with; None =
/// "default" = don't pass the flag. A composing harness fits the effort
/// against its configured family ([`fit_effort`]). An effort with no
/// flag mapped is None whatever the file holds — spawn would drop it
/// anyway.
pub fn launch_effort(descriptor: &HarnessDescriptor) -> Option<String> {
    if descriptor.effort.flag.is_none()
        && descriptor.effort.config_key.is_none()
        && !descriptor.compose_model_effort
    {
        return None;
    }
    let model = descriptor.default_model().map(str::to_string);
    let effort = descriptor.default_effort().map(str::to_string);
    fit_effort_in(descriptor, model.as_deref(), effort)
}

/// The fallback effort for a static list: `high`, else `medium`, else the
/// first the harness ships.
fn static_fallback_effort(efforts: &[String]) -> Option<&str> {
    efforts
        .iter()
        .find(|e| e.as_str() == "high")
        .or_else(|| efforts.iter().find(|e| e.as_str() == "medium"))
        .or_else(|| efforts.first())
        .map(String::as_str)
}

/// The effective descriptor `(kind, custom)` reads as: the registry row
/// with the `harnesses` map and the legacy per-harness keys folded in.
/// Loads the config fresh, like every other reader here. A broken entry still resolves (the picker, not the read,
/// hides it); launches refuse it with its reason. An id the registry no
/// longer names degrades to a placeholder under its own name, so rows
/// outliving their entry still render.
fn describe(kind: AgentKind, custom: Option<&str>) -> orion_core::harness::HarnessDescriptor {
    Config::load().effective_harness(kind, custom)
}

/// One setting row in the overlay; rows live on a page of it (`crate::settings`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingSpec {
    pub kind: SettingKind,
    pub label: &'static str,
    pub hint: &'static str,
    /// The heading the row sits under on its page; empty for none.
    pub group: &'static str,
}

/// What **Continue on** says after an account signed in as the session's
/// own email ([`Config::continue_targets`]).
pub const SAME_ACCOUNT: &str = " · same account";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    FollowNewSession,
    /// DICTATION's mic on every box, and `⌘D` (`crate::dictation`).
    Dictation,
    /// DICTATION's **Microphone** (`dictation_mic`): which input it hears.
    DictationMic,
    OutsideEditor,
    /// **Stop idle stacks after**: how long a dev stack may sit idle before
    /// the DAEMON stops it (`stacks.idle_stop`, `orion_core::stack`).
    IdleStackStop,
    DoneSound,
    FeedbackSound,
    Theme,
    Animations,
    Spotify,
    /// The account (or harness) `⌘N` starts a new agent on.
    QuickPromptKind,
    /// A project's base branch: what its new worktrees start from.
    BaseBranch,
    /// A project's ON WORKTREE DELETE: what deleting one of its worktrees
    /// does to the docker compose projects started in it.
    WorktreeContainers,
    /// A project's read-only Linear row: where its `LINEAR_API_KEY` was
    /// found, if anywhere, and what the last test said
    /// (`linear::key_status`); Enter asks Linear whose key it is.
    LinearKey,
    /// A connection's status row: whether that connection is
    /// set up. Nothing in the file behind it.
    Connection(Connection),
    /// MICROSOFT 365 › **Next meeting in the footer** (`microsoft.footer_meeting`).
    MicrosoftFooterMeeting,
    /// MICROSOFT 365 › **Takeaways from Teams transcripts** (`microsoft.takeaways`).
    MicrosoftTakeaways,
    /// MICROSOFT 365 › **Read every Teams meeting**
    /// (`microsoft.takeaways_every_meeting`).
    MicrosoftEveryMeeting,
    /// A project's **Link to meeting takeaways**
    /// (`projects.<repo>.takeaways`): whether takeaways may land in it.
    TakeawaysLink,
    /// A project's **Learn from merged PRs** (`projects.<repo>.knowledge`):
    /// whether its merges are harvested into rules (`crate::knowledge`).
    Knowledge,
    /// A project's **What it is** (`projects.<repo>.about`): the one line
    /// routing reads ([`crate::projects::about`]).
    About,
    /// A row of Settings' AWAY AND PHONE (`away`).
    Away(AwayField),
    /// A row of Settings' SLACK (`slack`).
    Slack(SlackField),
    /// GITHUB AND LINEAR › **Code reviews asked of you** (`inbox.code_reviews`):
    /// NEEDS YOU lists them.
    CodeReviews,
    /// GITHUB AND LINEAR › **Linear comments that mention you**
    /// (`inbox.linear_mentions`): NEEDS YOU lists your unread notifications.
    LinearMentions,
}

/// The AWAY AND PHONE rows, top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwayField {
    ScreenLock,
    Idle,
    /// Says which key toggles it; Enter toggles it too.
    ByHand,
    Phone,
    Quiet,
}

/// The SLACK rows under its status row, top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackField {
    Dms,
    Mentions,
    Threads,
    Channels,
    Keywords,
    Banner,
}

/// The idle times **Away after no keys or mouse** offers, in
/// minutes; 0 is never.
pub const AWAY_IDLE_MINUTES: &[u32] = &[0, 5, 10, 15, 30, 60];

/// The spans **Stop idle stacks after** offers (`stacks.idle_stop`).
const IDLE_STOP_CHOICES: &[&str] = &["off", "30m", "1h", "2h", "4h", "8h"];

/// An idle time as its row and list read it.
fn idle_label(minutes: u32) -> String {
    match minutes {
        0 => "never".into(),
        60 => "1 hour".into(),
        m => format!("{m} minutes"),
    }
}

/// Every choice of what goes to the phone, in the order they are listed.
const PHONE_CHOICES: &[&[PhoneKind]] = &[
    &[PhoneKind::Question, PhoneKind::Plan, PhoneKind::Crash],
    &[
        PhoneKind::Question,
        PhoneKind::Plan,
        PhoneKind::Crash,
        PhoneKind::Done,
    ],
    &[PhoneKind::Question, PhoneKind::Plan],
    &[PhoneKind::Question],
    &[PhoneKind::Plan],
    &[PhoneKind::Crash],
    &[],
];

/// One section of Settings with a status row, top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Slack,
    Microsoft,
}

/// **On worktree delete**'s policies as their row and list read them.
fn containers_label(policy: WorktreeContainers) -> &'static str {
    match policy {
        WorktreeContainers::Off => "leave them",
        WorktreeContainers::Stop => "stop them",
        WorktreeContainers::Remove => "remove them",
        WorktreeContainers::RemoveVolumes => "remove them with their volumes",
    }
}

/// What a connection that is not set up says.
pub const NOT_CONNECTED: &str = "not connected";

/// One row every harness has on its page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessField {
    Enabled,
    Model,
    Effort,
}

/// What an account's sign-in reads as, on the setup page.
const SIGNED_IN: &str = "signed in";
const SIGNED_OUT: &str = "not signed in";

/// One Claude account of the list, or the way to add one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountRow {
    /// A Claude account, by registry id: built-in Claude (the default
    /// account) or a `claude_accounts` entry.
    Account(String),
    /// **Add account**: another one, by its email.
    Add,
}

impl HarnessField {
    pub fn label(self) -> &'static str {
        match self {
            HarnessField::Enabled => "Enabled",
            HarnessField::Model => "Model",
            HarnessField::Effort => "Effort",
        }
    }
}

impl SettingKind {
    /// A row whose value is typed: [`Config::set_text`] writes it, or
    /// [`Config::set_project_text`] for a project's.
    pub fn is_text(self) -> bool {
        matches!(
            self,
            SettingKind::BaseBranch
                | SettingKind::About
                | SettingKind::Away(AwayField::Quiet)
                | SettingKind::Slack(SlackField::Channels | SlackField::Keywords)
        )
    }

    /// A row that is on or off ([`Config::toggle`],
    /// [`Config::toggle_project`]). What is neither this, typed nor a
    /// status is picked from a list ([`Config::choices`]).
    pub fn is_toggle(self) -> bool {
        use SettingKind::*;
        matches!(
            self,
            FollowNewSession
                | Animations
                | Spotify
                | Dictation
                | TakeawaysLink
                | Knowledge
                | MicrosoftFooterMeeting
                | MicrosoftTakeaways
                | MicrosoftEveryMeeting
                | Away(AwayField::ScreenLock)
                | Slack(SlackField::Dms | SlackField::Mentions | SlackField::Threads)
                | CodeReviews
                | LinearMentions
        )
    }

    /// A row on a project's page: its value is that project's, kept in its
    /// `projects` entry rather than at the top level of the file.
    pub fn is_project(self) -> bool {
        matches!(
            self,
            SettingKind::BaseBranch
                | SettingKind::WorktreeContainers
                | SettingKind::LinearKey
                | SettingKind::TakeawaysLink
                | SettingKind::Knowledge
                | SettingKind::About
        )
    }
}

/// Days since the Unix epoch of a proleptic Gregorian date (Howard
/// Hinnant's `days_from_civil`).
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The General page's rows, under their headings: how a launch goes, what
/// rings, and how orion looks.
pub const GENERAL_SETTINGS: &[SettingSpec] = &[
    SettingSpec {
        kind: SettingKind::QuickPromptKind,
        label: "New agents on",
        hint: "What {quick_prompt} starts a new agent on, at that account's model and effort",
        group: "Launching",
    },
    SettingSpec {
        kind: SettingKind::FollowNewSession,
        label: "Follow new session",
        hint: "A new agent's row comes under the cursor, the grid scrolled to it, without entering it (off = stay on the row you're on)",
        group: "Launching",
    },
    SettingSpec {
        kind: SettingKind::OutsideEditor,
        label: "Open files in",
        hint: "What {open_outside} opens a file or checkout in; auto is the first installed of Cursor, VS Code, Sublime Text",
        group: "Launching",
    },
    SettingSpec {
        kind: SettingKind::IdleStackStop,
        label: "Stop idle stacks after",
        hint: "A dev stack left up this long with nothing happening in its checkout (no session attached or left, no agent working, no start) is stopped as {toggle_stack} stops it (off = never)",
        group: "Launching",
    },
    SettingSpec {
        kind: SettingKind::DoneSound,
        label: "Turn finished",
        hint: "Ding, and notify an unfocused window, when a turn you haven't seen finishes. Moving through the list plays each; off silences both",
        group: "Sounds",
    },
    SettingSpec {
        kind: SettingKind::FeedbackSound,
        label: "Needs you",
        hint: "Ring, and notify an unfocused window, when a turn stops to ask you or crashes. Moving through the list plays each; off silences both",
        group: "Sounds",
    },
    SettingSpec {
        kind: SettingKind::Theme,
        label: "Theme",
        hint: "Accent colors used across the grid and overlays",
        group: "Look",
    },
    SettingSpec {
        kind: SettingKind::Animations,
        label: "Animations",
        hint: "Status text sweep and splash motion (off = fewer repaints)",
        group: "Look",
    },
    SettingSpec {
        kind: SettingKind::Spotify,
        label: "Spotify in footer",
        hint: "Show what Spotify is playing, with ⏮  ⏸ ⏭ buttons (macOS)",
        group: "Look",
    },
    SettingSpec {
        kind: SettingKind::Dictation,
        label: "Dictation",
        hint: "A mic on every text box, and {dictate} to talk into it — on this Mac, nothing sent anywhere (words it should expect: `dictation_words` in config.json)",
        group: "Dictation",
    },
    SettingSpec {
        kind: SettingKind::DictationMic,
        label: "Microphone",
        hint: "What dictation hears: auto is the Mac's input unless that is Bluetooth headphones, then the built-in mic; built-in always that; system whatever macOS picked; or one of the mics connected now",
        group: "Dictation",
    },
];

/// A project page's rows, the same for each project: what it is, where
/// its worktrees start, what deleting one does, its Linear key, and what
/// orion learns from it.
pub const PROJECT_SETTINGS: &[SettingSpec] = &[
    SettingSpec {
        kind: SettingKind::About,
        label: "What it is",
        hint: ABOUT_HINT,
        group: "",
    },
    SettingSpec {
        kind: SettingKind::BaseBranch,
        label: "Base branch",
        hint: "Branch this project's new worktrees start from. auto is dev where origin has one, else origin's default branch (empty = auto)",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::WorktreeContainers,
        label: "On worktree delete",
        hint: "What deleting one of this project's worktrees does to the docker compose projects started in it: leave them, stop them, remove them, or remove them with their volumes (data included)",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::LinearKey,
        label: "Linear key",
        hint: "Where this project's LINEAR_API_KEY comes from — its .env.local, then its .env, then orion's own environment — never the key itself. Enter asks Linear whose key it is",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::TakeawaysLink,
        label: "Link to meeting takeaways",
        hint: "Whether takeaways from your meetings can be placed in this project's todos",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::Knowledge,
        label: "Learn from merged PRs",
        hint: KNOWLEDGE_HINT,
        group: "",
    },
];

/// **Learn from merged PRs**' explanation.
pub const KNOWLEDGE_HINT: &str = "Whether Opus reads each pull request merged here for the rules you set, and orion proposes them in a knowledge pull request and checks them daily. Off unless switched on, or the repo already has .orion/decisions/harvested/";

/// **What it is**'s explanation.
pub const ABOUT_HINT: &str = "Orion writes \"What it is\" when you add a project, from its README and recent PRs. Edit it if takeaways land in the wrong place";

/// What every AWAY AND PHONE row explains (design 5.2).
const AWAY_EXPLAINED: &str = "The screen locking counts as away. An agent that starts waiting then goes to your phone straight away.";

/// The Away and phone page's rows.
pub const AWAY_SETTINGS: &[SettingSpec] = &[
    SettingSpec {
        kind: SettingKind::Away(AwayField::ScreenLock),
        label: "Away when the screen locks",
        hint: AWAY_EXPLAINED,
        group: "",
    },
    SettingSpec {
        kind: SettingKind::Away(AwayField::Idle),
        label: "Away after no keys or mouse",
        hint: AWAY_EXPLAINED,
        group: "",
    },
    SettingSpec {
        kind: SettingKind::Away(AwayField::ByHand),
        label: "Away by hand",
        hint: "{away_toggle} anywhere says you are away until your next key; Enter here does too. Being in a meeting is never away",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::Away(AwayField::Phone),
        label: "Send to your phone while away",
        hint: AWAY_EXPLAINED,
        group: "",
    },
    SettingSpec {
        kind: SettingKind::Away(AwayField::Quiet),
        label: "Quiet hours",
        hint: "Nothing goes to your phone between these times, like 22:00 to 07:00 (empty = off)",
        group: "",
    },
];

/// The Slack page's rows, its status row first.
pub const SLACK_SETTINGS: &[SettingSpec] = &[
    SettingSpec {
        kind: SettingKind::Connection(Connection::Slack),
        label: "Workspace",
        hint: "Enter asks for the Orion app's three tokens (docs/2026-11-07-needs-you/slack-manifest.json makes the app)",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::Slack(SlackField::Dms),
        label: "Direct messages",
        hint: "Slack messages waiting for you show in Needs you",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::Slack(SlackField::Mentions),
        label: "Mentions of you",
        hint: "Slack messages waiting for you show in Needs you",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::Slack(SlackField::Threads),
        label: "Threads you're in",
        hint: "Slack messages waiting for you show in Needs you",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::Slack(SlackField::Channels),
        label: "Channels, every message",
        hint: "Channels whose every message shows in Needs you, like #eng, #deploys (empty = none)",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::Slack(SlackField::Keywords),
        label: "Keywords",
        hint: "Words that put a message in Needs you wherever it is, separated by commas (empty = none)",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::Slack(SlackField::Banner),
        label: "Banner and sound",
        hint: "Which Slack messages ring and show a banner as they arrive",
        group: "",
    },
];

/// The Microsoft 365 page's rows, its status row first.
pub const MICROSOFT_SETTINGS: &[SettingSpec] = &[
    SettingSpec {
        kind: SettingKind::Connection(Connection::Microsoft),
        label: "Account",
        hint: "Enter signs in to Microsoft 365 in the browser, first asking for your organisation's client and tenant IDs",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::MicrosoftFooterMeeting,
        label: "Next meeting in the footer",
        hint: "Show your next meeting in the footer from an hour before it starts",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::MicrosoftTakeaways,
        label: "Takeaways from Teams transcripts",
        hint: "When a Teams meeting's transcript lands, pull out the takeaways for you to place in your todos",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::MicrosoftEveryMeeting,
        label: "Read every Teams meeting",
        hint: "Off: takeaways read only the meetings you pick on the {palette} board's calendar (space) and the series you always read (a). On: every Teams meeting that ends",
        group: "",
    },
];

/// The GitHub and Linear page's rows.
pub const GITHUB_LINEAR_SETTINGS: &[SettingSpec] = &[
    SettingSpec {
        kind: SettingKind::CodeReviews,
        label: "Code reviews asked of you",
        hint: "Pull requests that ask you to review them show in Needs you: your projects' own, and every other repo's through gh",
        group: "",
    },
    SettingSpec {
        kind: SettingKind::LinearMentions,
        label: "Linear tickets and mentions",
        hint: "Your live Linear tickets (triage, todo, in progress) and unread notifications about them show in Needs you, asked with each project's LINEAR_API_KEY. Marking one done there marks its notifications read in Linear",
        group: "",
    },
];

/// Every declared setting, page by page.
pub fn all_settings() -> impl Iterator<Item = &'static SettingSpec> {
    [
        GENERAL_SETTINGS,
        PROJECT_SETTINGS,
        AWAY_SETTINGS,
        SLACK_SETTINGS,
        MICROSOFT_SETTINGS,
        GITHUB_LINEAR_SETTINGS,
    ]
    .into_iter()
    .flatten()
}

/// The row declared for `kind`, whichever page it is on.
pub fn spec_for(kind: SettingKind) -> Option<&'static SettingSpec> {
    all_settings().find(|spec| spec.kind == kind)
}

/// A value row's hint — led, on the row that picks an app, by what is
/// installed on this machine.
pub fn setting_hint(spec: &SettingSpec) -> String {
    let installed = match spec.kind {
        SettingKind::OutsideEditor => crate::outside_editor::installed_here(),
        _ => return spec.hint.to_string(),
    };
    let list = match installed.as_slice() {
        [] => "none".to_string(),
        names => names.join(", "),
    };
    format!("Installed: {list}. {}", spec.hint)
}

/// One `account_tags` entry: what an account's ACCOUNT CHIP shows and
/// the tint it is filled with, in place of what orion would pick.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct AccountTagOverride {
    /// The chip's letter or glyph, one character (**Letter** in Settings).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// The two letters the tag showed before it was a chip: the chip
    /// shows the first while no `icon` is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// An index into the tag tints ([`crate::theme::ACCOUNT_TINTS`])
    /// (**Colour** in Settings).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tint: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// MOVED to each project's **Base branch** (`projects.<repo>.base_branch`):
    /// through 2.x one branch every project's new worktrees started from.
    /// Read, never written; [`Config::adopt_project_keys`] copies it into
    /// every project once the tree is known, and the save after drops it.
    #[serde(skip_serializing)]
    pub worktree_base_branch: Option<String>,
    /// MOVED to each project's **On worktree delete**
    /// (`projects.<repo>.worktree_containers`), as `worktree_base_branch`.
    #[serde(skip_serializing)]
    pub worktree_containers: Option<String>,
    /// OPEN IN APP: the GUI editor ⌘O hands a file or a checkout to —
    /// `auto` (the default: the first installed of Cursor, VS Code,
    /// Sublime Text, else what macOS's `open` picks), `cursor`, `vscode`
    /// or `sublime`. See `outside_editor`.
    pub outside_editor: String,
    /// LINEAR ACCOUNT: whose issues ⌘L lists. Empty — the default — is
    /// the owner of the project's `LINEAR_API_KEY`, which for a personal
    /// key is the user; an email names another member of the workspace,
    /// for a key a team shares. Always written to `config.local.json`
    /// ([`LOCAL_KEYS`]), so a `config.json` copied to another machine never
    /// carries it. Hand-edited: no Settings row.
    pub linear_assignee_email: String,
    /// FIRST-RUN ONBOARDING has been finished or skipped. Local-only so a
    /// shared `config.json` does not skip the wizard on a new machine.
    #[serde(default)]
    pub onboarded: bool,
    /// The orion version this machine last saw WHAT'S NEW for
    /// (`crate::whats_new`): the next launch of a newer build opens on the
    /// releases since. Empty on a config from before it existed. Local-only.
    #[serde(default)]
    pub seen_version: String,
    /// What rings when a turn reaches FINISHED with nobody watching it:
    /// "off", "bell" (terminal BEL) or the name of a macOS system sound
    /// (`Glass` by default, `Ping`, …; see [`SOUNDS`]). Resolved by
    /// [`Config::done_sound`], which falls back to the bell wherever
    /// `afplay` can't reach the user's speakers. When it rings — once the
    /// finish settles, once per unseen spell, never inside the fold of the
    /// last sound — is up to `app::DoneSounds`. The one knob for both the DONE
    /// SOUND and the `<session> finished` desktop notification an
    /// unfocused terminal window gets: "off" silences the pair.
    pub done_sound: String,
    /// What rings when a turn stops at NEEDS FEEDBACK — a permission
    /// prompt or a question the agent is parked on — or its CLI dies with
    /// an error mid-turn. Same values and resolution as `done_sound`;
    /// `Sosumi` by default so red and green sound different from the next
    /// room. The one knob for both the FEEDBACK SOUND and the desktop
    /// notification an unfocused terminal window gets: "off" silences the
    /// pair.
    pub feedback_sound: String,
    /// Color theme name (see `theme::THEMES`). Unknown names fall back to
    /// the default theme.
    pub theme: String,
    /// Master switch for the TUI's animations (the running/needs-feedback
    /// status-text sweep and the splash's motion). Off trades them for
    /// fewer repaints on constrained machines.
    pub animations: bool,
    /// BASE SYNC's freshness: how old a project's last `git fetch` of
    /// origin may be when you switch to it before it is fetched again —
    /// `"30m"` (the default), `"15m"`, `"2h"`, or `"off"` for never. Read
    /// through [`Config::base_fetch_after`]. Hand-edited: no Settings row.
    pub base_fetch: String,
    /// SPOTIFY IN FOOTER: the footer's readout of what the Spotify desktop
    /// app is playing, `♪ Midnight City · M83  ⏮  ⏸ ⏭`, its glyphs buttons
    /// (`crate::spotify`). macOS only, asked over AppleScript; on by
    /// default, and nothing shows while Spotify is closed. Off, the poll
    /// stops too.
    pub spotify: bool,
    /// DICTATION (`crate::dictation`): the mic on every text box and `⌘D`.
    /// On by default; a Mac without the helper or the OS for it shows no
    /// mic either way.
    pub dictation: bool,
    /// Words DICTATION should expect — project names, jargon, people — as
    /// the speech engine's contextual strings. Hand-edited: no Settings row.
    pub dictation_words: Vec<String>,
    /// DICTATION's **Microphone**: `"auto"` (the default) listens to
    /// macOS's default input unless that is a Bluetooth device — paired
    /// headphones take the default over with a call-quality mic — when
    /// it takes the built-in mic instead; `"built-in"` always the Mac's
    /// own; `"system"` whatever macOS picked; anything else a device's
    /// name, `auto` while it isn't connected (`listen/orion-listen.swift`).
    pub dictation_mic: String,
    /// Leave draft pull requests out of the PROJECT OPEN PRS GROUP and the
    /// `/` PALETTE's pull-request rows, so browsing what's open shows only
    /// the rows asking for a reviewer. A view filter, not a fetch filter:
    /// the open list's query still returns the drafts and the cache holds
    /// them, so switching this off shows them again at once, and a draft
    /// marked ready on GitHub joins the rows on the next refresh. Never
    /// touches a checkout, its sessions, or the checkout's own PR ROW in
    /// the SESSIONS PANEL — those describe work you have, not work you are
    /// browsing. Off by default; hand-edited, with no Settings row.
    pub hide_draft_prs: bool,
    /// Whether the DIFF VIEWER lists its files as the directory tree
    /// rather than flat paths — no Settings row: `⌘B` flips an open viewer
    /// and remembers it here, so the next `⌘E` opens the same way. On by
    /// default.
    pub diff_tree_view: bool,
    /// MOVED to each project's remembered merge method
    /// (`projects.<repo>.merge_method`, written by every merge), as
    /// `worktree_base_branch`: through 2.x the one method every merge form
    /// opened on.
    #[serde(skip_serializing)]
    pub pr_merge_method: Option<String>,
    /// RETIRED: **Auto-fix my PRs**, through 2.x — `off`, or anything else
    /// (`auto`, an older `ask`) for on. Read, never written, and left in
    /// the file for the older builds that read it: its value seeds the
    /// PR fixer's `automations.per.pr_fixer.on` once
    /// ([`Config::migrate`]).
    #[serde(skip_serializing)]
    pub pr_autofix: Option<String>,
    /// MOVED to the **PR autofix** SYSTEM PRESET's model and effort:
    /// through 2.x the autofix agent's fallback model and effort. Read,
    /// never written; [`Config::move_into_presets`] carries them across as
    /// orion starts, and the save after drops them.
    #[serde(skip_serializing)]
    pub autofix_model: Option<String>,
    #[serde(skip_serializing)]
    pub autofix_effort: Option<String>,
    /// MOVED to the **Week review** SYSTEM PRESET's harness, model and
    /// effort, as `autofix_model`: the Claude account the week in review
    /// was written through (empty = the default agent's), and its model
    /// and effort (empty = sonnet, medium).
    #[serde(skip_serializing)]
    pub review_account: Option<String>,
    #[serde(skip_serializing)]
    pub review_model: Option<String>,
    #[serde(skip_serializing)]
    pub review_effort: Option<String>,
    /// PROJECT SETTINGS: one [`ProjectSettings`] per project set up
    /// differently from the rest, keyed by the project's repo path as the
    /// DAEMON stores it — what Settings → Projects edits for the
    /// selected project. A project with no entry reads as the defaults
    /// ([`ProjectSettings::default`]), and an entry that says nothing they
    /// don't is dropped on save ([`Config::set_project`]), so
    /// the map names only the projects that differ. One key to the file's
    /// rules: a value in here this build can't read costs the whole map,
    /// not one project.
    pub projects: BTreeMap<PathBuf, ProjectSettings>,
    /// MOVED to `harnesses.<id>.model_default` / `effort_default`, the one
    /// place every harness — every Claude account among them — keeps its
    /// default model and effort: through 2.x the built-ins' flat keys,
    /// `claude_model` and the rest. Read, never written;
    /// [`Config::move_harness_keys`] carries them across on load, and the
    /// save after drops them.
    #[serde(skip_serializing)]
    pub claude_model: Option<String>,
    /// The Claude model rows the pickers, Settings and the PRESET
    /// EDITOR offer, verbatim, in place of the built-in aliases — for an
    /// organization allowlist or a provider (Bedrock, Vertex, a gateway)
    /// whose ids the aliases don't reach: `["claude-sonnet-5",
    /// "us.anthropic.claude-opus-5-v1:0"]`. Empty (the default) means the
    /// list follows Claude Code's own `availableModels` when one is on
    /// disk, else the aliases; see `claude_catalogue.rs`. Hand-edited only.
    pub claude_models: Vec<String>,
    #[serde(skip_serializing)]
    pub claude_effort: Option<String>,
    #[serde(skip_serializing)]
    pub codex_model: Option<String>,
    #[serde(skip_serializing)]
    pub codex_effort: Option<String>,
    #[serde(skip_serializing)]
    pub cursor_model: Option<String>,
    #[serde(skip_serializing)]
    pub cursor_effort: Option<String>,
    #[serde(skip_serializing)]
    pub opencode_model: Option<String>,
    /// Which AGENT KINDS the NEW AGENT PICKER offers. Off leaves that
    /// harness out of the picker and the PR SESSION picker; sessions that already
    /// exist keep attaching, resuming and restarting as before. Off until
    /// first-run onboarding or Settings → Accounts turns one on. Tests keep
    /// them on so an empty `{}` fixture still offers every built-in.
    pub claude_enabled: bool,
    pub codex_enabled: bool,
    pub cursor_enabled: bool,
    pub opencode_enabled: bool,
    /// Per-harness deltas over the compiled-in registry (`harnesses` in
    /// config.json): disable a built-in, repoint a program, rename a
    /// flag, or define a whole new CLI. Merged by
    /// [`Config::harness_registry`]; Settings, the `n` picker, the
    /// `e` presets, spawn and hooks all read the merged rows. A hand edit
    /// that breaks one entry refuses its launches with the reason, never
    /// the whole file (see `orion_core::settings`). Written even when
    /// empty: a save patches only the keys it writes, so a map emptied by
    /// removing its last entry (an account's deltas, say) has to be. A
    /// file with no `harnesses` key at all reads as a fresh config does
    /// ([`default_harnesses`]); one that has the key is read as written.
    #[serde(default = "default_harnesses")]
    pub harnesses: BTreeMap<String, orion_core::harness::HarnessOverride>,
    /// CLAUDE ACCOUNTS beyond the default one (`claude_accounts`): each a
    /// Claude Code config dir under a stable id, `{"id": "claude-2",
    /// "config_dir": "~/.claude-2"}`, launched as Claude's own row with
    /// `CLAUDE_CONFIG_DIR` pointing there ([`Config::harness_registry`]).
    /// Settings and first-run onboarding add and remove them; empty by
    /// default.
    pub claude_accounts: Vec<orion_core::claude_account::ClaudeAccount>,
    /// The ACCOUNT CHIP a Claude account's rows wear, set on its page
    /// in Settings or by hand: by account id (`claude` for the
    /// default one), `{"icon": "★", "tint": 2}`, either half alone. An
    /// account with no entry gets a letter from its name or email and the
    /// next tint in line ([`crate::claude_accounts::account_tag`]).
    /// Written only while set.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub account_tags: BTreeMap<String, AccountTagOverride>,
    /// Which AGENT KIND the QUICK PROMPT hotkey launches. Its model and
    /// effort come from that kind's own defaults above, so the setting is
    /// one name, not a third model/effort pair. Read through
    /// [`Config::quick_prompt_kind`], which steps around a harness that has
    /// since been switched off.
    pub quick_prompt_kind: String,
    /// FOLLOW NEW SESSION: a QUICK PROMPT launch lands the cursor on the
    /// new session's card — the grid scrolled to it, the pane showing it,
    /// the keys still on the cards — so a run of launches can be watched
    /// going up. It selects the card and never enters its terminal. On by
    /// default, a config predating the key too. Off, the cursor, the pane
    /// and FOCUS stay on the session the user was on while the new card
    /// goes up in its band, as a BACKGROUND LAUNCH already does for
    /// another project. Only a launch fired from a session card holds
    /// still: with no card under the cursor there is nothing to keep, and
    /// the cursor lands on the new session either way.
    pub follow_new_session: bool,
    /// Hotkey overrides, keyed by `keymap::ActionSpec::id`; the value is a
    /// comma-separated chord list (`"j, down"`), and an empty string means
    /// deliberately unbound. Only rows that differ from the defaults are
    /// written, so the file stays small and new defaults reach existing
    /// installs. See [`crate::keymap`].
    pub keybindings: BTreeMap<String, String>,
    /// Settings → General › Launching › **Stop idle stacks after**: what
    /// the DAEMON does about dev stacks left up (`orion_core::stack`).
    pub stacks: orion_core::stack::StackSettings,
    /// Settings → Connections → Away and phone.
    pub away: AwaySettings,
    /// Settings → Connections → Slack: what counts as a message for you.
    pub slack: SlackSettings,
    /// Settings → Connections → Microsoft 365: the Entra app orion signs
    /// in through, and what it reads.
    pub microsoft: MicrosoftSettings,
    /// Settings → Connections → GitHub and Linear: what Needs you lists.
    pub inbox: InboxSettings,
    /// AUTOMATIONS (`⌘J`): the running cap, and each automation's own
    /// settings (`crate::automations::config`).
    pub automations: crate::automations::config::AutomationsSettings,
    /// The software factory's switches that have no screen yet:
    /// `factory.auto_merge` (`crate::pr_body`) and
    /// `factory.knowledge_auto_merge` (`crate::knowledge`).
    pub factory: crate::pr_body::FactorySettings,
    /// `knowledge.models`: what each knowledge step asks
    /// (`crate::knowledge::KnowledgeSettings`).
    pub knowledge: crate::knowledge::KnowledgeSettings,
    /// Keys the files held that this build could not read; they loaded as
    /// defaults. Never written: [`Config::save`] reads it to leave those
    /// stored values alone — most likely a newer orion's — unless the
    /// setting has been changed since. See `orion_core::settings`.
    #[serde(skip)]
    pub skipped: BTreeSet<String>,
}

/// One project's own settings — the rows of its page in Settings — kept
/// under the project's repo path in [`Config::projects`]. Read through
/// [`Config::project`], which supplies the defaults for a project with no
/// entry; written through [`Config::set_project`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct ProjectSettings {
    /// The branch this project's new WORKTREES start from when nobody
    /// named a base (a bare `orion worktree`, the QUICK PROMPT's **+ new
    /// worktree**). Empty — shown as `auto` — is origin's `dev` when it
    /// has one, else its own default branch, freshly fetched
    /// ([`Config::base_branch`]); a name (`dev`, `master`) is
    /// origin's fetched copy of that branch when origin has one, else the
    /// checkout's local branch of that name, else origin's default. The
    /// DAEMON reads it (`orion-daemon/src/config.rs`); the TUI edits it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub base_branch: String,
    /// ON WORKTREE DELETE: what deleting one of this project's worktrees
    /// does to the docker compose projects started in it — `stop`,
    /// `remove` or `remove+volumes`; empty (shown as `off`) leaves them
    /// running. The DAEMON reads it (`containers`); the TUI cycles it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub worktree_containers: String,
    /// The method this project's last merge from the PULL REQUESTS MODAL
    /// took — `squash`, `merge` or `rebase` — which its next merge form
    /// opens on ([`Config::merge_method`]). No row: every merge writes it.
    /// Empty is squash.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub merge_method: String,
    /// **Link to meeting takeaways**: whether meeting takeaways may be
    /// placed in this project's todos. On by default, and left out of the
    /// file while on.
    #[serde(skip_serializing_if = "is_true")]
    pub takeaways: bool,
    /// **Learn from merged PRs**: whether `crate::knowledge` harvests this
    /// project's merges, checks its pages and proposes them. Unset is on
    /// only for a repo whose checkout has harvested pages already
    /// ([`crate::knowledge::harvested_here`]); left out of the file while
    /// it matches that.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub knowledge: Option<bool>,
    /// **What it is**: one line saying what the project is, which routing
    /// reads (`projects::about`). orion writes it; the user may edit it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub about: String,
    /// Keys in the entry this build doesn't know — a newer orion's, most
    /// likely, or the retired `hide_root_worktree` an older one wrote —
    /// carried through a save untouched, as the file's top-level keys
    /// are. An entry holding one is never dropped as "all default". The
    /// dead ones ([`DEAD_PROJECT_KEYS`]) never get here.
    #[serde(flatten)]
    pub other: BTreeMap<String, serde_json::Value>,
}

impl Default for ProjectSettings {
    fn default() -> Self {
        Self {
            base_branch: String::new(),
            worktree_containers: String::new(),
            merge_method: String::new(),
            takeaways: true,
            knowledge: None,
            about: String::new(),
            other: BTreeMap::new(),
        }
    }
}

fn is_true(value: &bool) -> bool {
    *value
}

impl ProjectSettings {
    /// Whether **Learn from merged PRs** is on for the project checked
    /// out at `repo_path`: as switched, else on where harvested pages are.
    pub fn knowledge_on(&self, repo_path: &Path) -> bool {
        self.knowledge
            .unwrap_or_else(|| crate::knowledge::harvested_here(repo_path))
    }

    /// Whether a project's row holds what a project with no entry has.
    pub fn is_default(&self, kind: SettingKind) -> bool {
        self.value_label(kind) == Self::default().value_label(kind)
    }

    /// The overlay's label for a project's row
    /// ([`SettingKind::is_project`]); empty for a row that is not one, and
    /// for the status row, which is the app's to tell.
    pub fn value_label(&self, kind: SettingKind) -> String {
        match kind {
            SettingKind::BaseBranch => blank_as(&self.base_branch, AUTO_CHOICE),
            SettingKind::WorktreeContainers => containers_label(self.containers()).into(),
            SettingKind::TakeawaysLink => on_off(self.takeaways).into(),
            SettingKind::Knowledge => on_off(self.knowledge.unwrap_or(false)).into(),
            SettingKind::About => blank_as(&self.about, crate::projects::NOT_WRITTEN),
            _ => String::new(),
        }
    }

    /// The **On worktree delete** policy; a word this build doesn't know
    /// is `off`.
    pub fn containers(&self) -> WorktreeContainers {
        WorktreeContainers::parse(&self.worktree_containers)
    }

    /// The stored text of a typed project's row as its prompt pre-fills
    /// it — `""` for an unset row, never the `not set` the overlay shows
    /// in its place. Empty for a row that is not typed.
    pub fn text_value(&self, kind: SettingKind) -> String {
        match kind {
            SettingKind::BaseBranch => self.base_branch.clone(),
            SettingKind::About => self.about.clone(),
            _ => String::new(),
        }
    }

    /// Write a typed value into a typed project's row, trimmed. Empty
    /// puts the row back on its default. False for a row that is not a
    /// typed project row — nothing changes.
    pub fn set_text(&mut self, kind: SettingKind, value: &str) -> bool {
        let field = match kind {
            SettingKind::BaseBranch => &mut self.base_branch,
            SettingKind::About => &mut self.about,
            _ => return false,
        };
        *field = value.trim().to_string();
        true
    }

    /// Set **On worktree delete** to `word`; one this build doesn't know is
    /// `off`, which is stored as nothing, so a project back on the defaults
    /// leaves no entry.
    pub fn set_containers(&mut self, word: &str) {
        self.worktree_containers = match WorktreeContainers::parse(word) {
            WorktreeContainers::Off => String::new(),
            policy => policy.as_str().to_string(),
        };
    }

    /// Keep `method` as the one this project merges by. Squash, where a
    /// project with no memory starts, is stored as nothing, so a project
    /// back on it leaves no entry.
    pub fn set_merge_method(&mut self, method: crate::pr_actions::MergeMethod) {
        self.merge_method = match method {
            crate::pr_actions::MergeMethod::Squash => String::new(),
            other => other.as_str().to_string(),
        };
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            worktree_base_branch: None,
            worktree_containers: None,
            outside_editor: crate::outside_editor::AUTO.into(),
            linear_assignee_email: String::new(),
            onboarded: false,
            seen_version: String::new(),
            done_sound: "Glass".into(),
            feedback_sound: "Sosumi".into(),
            theme: "default".into(),
            animations: true,
            base_fetch: DEFAULT_BASE_FETCH.into(),
            spotify: true,
            dictation: true,
            dictation_words: Vec::new(),
            dictation_mic: crate::dictation::MIC_AUTO.into(),
            hide_draft_prs: false,
            diff_tree_view: true,
            pr_merge_method: None,
            pr_autofix: None,
            autofix_model: None,
            autofix_effort: None,
            review_account: None,
            review_model: None,
            review_effort: None,
            projects: BTreeMap::new(),
            claude_model: None,
            claude_models: Vec::new(),
            claude_effort: None,
            codex_model: None,
            codex_effort: None,
            cursor_model: None,
            cursor_effort: None,
            opencode_model: None,
            claude_enabled: cfg!(test),
            codex_enabled: cfg!(test),
            cursor_enabled: cfg!(test),
            opencode_enabled: cfg!(test),
            harnesses: default_harnesses(),
            claude_accounts: Vec::new(),
            account_tags: BTreeMap::new(),
            quick_prompt_kind: AgentKind::Claude.as_str().into(),
            follow_new_session: true,
            keybindings: BTreeMap::new(),
            stacks: Default::default(),
            away: AwaySettings::default(),
            slack: SlackSettings::default(),
            microsoft: MicrosoftSettings::default(),
            inbox: InboxSettings::default(),
            automations: Default::default(),
            factory: Default::default(),
            knowledge: Default::default(),
            skipped: BTreeSet::new(),
        }
    }
}

/// `away` in the config file, and what may go to your phone then: shared
/// with the daemon, which acts on them (`orion_core::away`).
pub use orion_core::away::{AwaySettings, PhoneKind};

/// Which Slack messages bring a banner and a sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BannerWhen {
    Every,
    #[default]
    DmsAndMentions,
    Never,
}

impl BannerWhen {
    /// In the order **Banner and sound** steps them.
    pub const ALL: [BannerWhen; 3] = [
        BannerWhen::DmsAndMentions,
        BannerWhen::Every,
        BannerWhen::Never,
    ];

    pub fn label(self) -> &'static str {
        match self {
            BannerWhen::Every => "every message",
            BannerWhen::DmsAndMentions => "DMs and mentions",
            BannerWhen::Never => "never",
        }
    }
}

/// `slack` in the config file: which messages are for you.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct SlackSettings {
    /// Every direct message.
    pub dms: bool,
    /// Mentions of you, in every channel.
    pub mentions: bool,
    /// New replies in threads you're in.
    pub threads: bool,
    /// Channels whose every message counts, by name.
    pub channels: Vec<String>,
    /// Words that make a message count wherever it is.
    pub keywords: Vec<String>,
    pub banner: BannerWhen,
}

impl Default for SlackSettings {
    fn default() -> Self {
        Self {
            dms: true,
            mentions: true,
            threads: true,
            channels: Vec::new(),
            keywords: Vec::new(),
            banner: BannerWhen::default(),
        }
    }
}

/// `microsoft` in the config file. The client and tenant ids are not
/// secret, so a team shares one Entra app.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct MicrosoftSettings {
    pub client_id: String,
    pub tenant: String,
    /// The next meeting in the footer.
    pub footer_meeting: bool,
    /// Takeaways from Teams transcripts.
    pub takeaways: bool,
    /// Every Teams meeting's transcript read, not only the ones picked on
    /// the NEEDS YOU board's calendar.
    pub takeaways_every_meeting: bool,
}

impl Default for MicrosoftSettings {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            tenant: "organizations".into(),
            footer_meeting: true,
            takeaways: true,
            takeaways_every_meeting: false,
        }
    }
}

/// `inbox` in the config file: what GitHub and Linear put in Needs you.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct InboxSettings {
    /// Code reviews asked of you.
    pub code_reviews: bool,
    /// Linear comments that mention you.
    pub linear_mentions: bool,
}

impl Default for InboxSettings {
    fn default() -> Self {
        Self {
            code_reviews: true,
            linear_mentions: true,
        }
    }
}

/// Keys a save always writes to `config.local.json`, never to the
/// `config.json` that is copied or shared between machines (a dotfiles
/// checkout, a backup): who the user is stays on this one. The local file is created for a key set away
/// from its default, and an unreadable one is never rewritten — the key
/// goes unsaved instead.
const LOCAL_KEYS: &[&str] = &["linear_assignee_email", "onboarded", "seen_version"];

/// Production starts with every harness off, including grok (whose
/// built-in default is on, so the map has to say otherwise) — a fresh
/// config, and a `config.json` with no `harnesses` key at all, which is
/// why the field's serde default is this too: serde's own default for a
/// missing field is an empty map, which left Grok Build on. Tests keep an
/// empty map so `{}` still offers the compiled-in set, unless they ask
/// for the shipped one ([`with_shipped_defaults`]).
fn default_harnesses() -> BTreeMap<String, orion_core::harness::HarnessOverride> {
    #[cfg(test)]
    if !SHIPPED_DEFAULTS.with(std::cell::Cell::get) {
        return BTreeMap::new();
    }
    let mut harnesses = BTreeMap::new();
    harnesses.insert(
        "grok".into(),
        orion_core::harness::HarnessOverride {
            enabled: Some(false),
            ..Default::default()
        },
    );
    harnesses
}

/// Load the settings, apply `edit` and save them: for a setting an action
/// changes as it happens (setup's rows, the version what's new was seen
/// at, the method a merge took, how `⌘B` left the file list). A save that
/// fails is logged, and nothing waits on it.
pub fn persist(edit: impl FnOnce(&mut Config)) {
    let mut cfg = Config::load();
    edit(&mut cfg);
    if let Err(err) = cfg.try_save() {
        tracing::warn!(%err, "couldn't save the settings");
    }
}

impl Config {
    pub fn load() -> Self {
        let cfg = load_layers(&settings_path(), &local_settings_path());
        // The Claude model rows follow `claude_models` live, as every
        // other hand edit does. Not under test: the list is process-global
        // and a test that never pinned the path would install the dev's.
        #[cfg(not(test))]
        crate::claude_catalogue::sync_config(&cfg.claude_models);
        cfg
    }

    /// The settings as [`load`](Self::load) reads them, read again only
    /// when either file changed (THE CONFIG CACHE). For the hot paths —
    /// every checkout read, the automations' turn, the knowledge beat —
    /// which used to parse both files and their JSON each time they ran,
    /// a few hundred times a minute between them. A hand edit, a save
    /// from Settings, another orion's save: each moves a file's stamp and
    /// the next call reads it. Read-only: a caller that edits and saves
    /// still loads its own copy.
    pub fn cached() -> std::sync::Arc<Self> {
        // A test's config lives in a thread-local path override; a cache
        // shared across test threads would hand one test another's file.
        #[cfg(test)]
        {
            std::sync::Arc::new(Self::load())
        }
        #[cfg(not(test))]
        {
            static CACHE: orion_core::settings::Cache<Config> = orion_core::settings::Cache::new();
            CACHE.get(&settings_path(), &local_settings_path(), Self::load)
        }
    }

    /// Patch this config's known keys into the settings files, preserving
    /// any other fields already there: a key `config.local.json` holds goes
    /// back into it, every other key into `config.json`.
    pub fn save(&self) -> std::io::Result<()> {
        // A test that reaches a save without pinning the path would write
        // the dev's own settings file (and `ORION_DATA_DIR` only moves it
        // to their dev instance's, which is no better). Saves hang off
        // ordinary keystrokes now — `Shift+W` is one — so make the miss
        // loud instead of leaving it to be noticed in a diff later.
        #[cfg(test)]
        assert!(
            CONFIG_PATH_OVERRIDE.with(|p| p.borrow().is_some()),
            "Config::save() in a test without a path override — wrap the \
             test body in config::with_config_path (or with_default_config)"
        );
        self.write_layers(&settings_path(), &local_settings_path(), false)
    }

    /// [`save`] that no-ops in a test that never pinned a config path, so
    /// first-run onboarding can stamp `onboarded` without writing the
    /// developer's real settings.
    pub fn try_save(&self) -> std::io::Result<()> {
        #[cfg(test)]
        if CONFIG_PATH_OVERRIDE.with(|p| p.borrow().is_none()) {
            return Ok(());
        }
        self.save()
    }

    /// Put every setting back to its default and return the result.
    /// `config.json` is rewritten from scratch rather than patched like
    /// [`Config::save`] and `config.local.json` is removed, so keys the
    /// overlay doesn't own — anything hand-added — go too: a reset reads as
    /// if neither file had ever been edited.
    pub fn reset_to_defaults() -> std::io::Result<Self> {
        #[cfg(test)]
        assert!(
            CONFIG_PATH_OVERRIDE.with(|p| p.borrow().is_some()),
            "Config::reset_to_defaults() in a test without a path override — wrap \
             the test body in config::with_config_path (or with_default_config)"
        );
        let local = local_settings_path();
        match std::fs::remove_file(&local) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
        let cfg = Self::default();
        cfg.write_layers(&settings_path(), &local, true)?;
        Ok(cfg)
    }

    /// Write this config's known keys into the two layers and swap each
    /// file that changed into place atomically. `fresh` starts `config.json`
    /// from an empty object instead of patching what is there.
    fn write_layers(&self, path: &Path, local: &Path, fresh: bool) -> std::io::Result<()> {
        use orion_core::settings;
        let mut root = if fresh {
            settings::Object::new()
        } else {
            patchable_object(path)?
        };
        // A local layer that isn't a readable object was ignored on load,
        // so it holds no keys — and is never rewritten from a partial view.
        let local_read = settings::read_object(local);
        let local_unreadable = local_read.is_err();
        let mut local_root = local_read.ok().flatten();
        let serde_json::Value::Object(known) = serde_json::to_value(self).map_err(invalid_data)?
        else {
            unreachable!("Config serializes to a JSON object");
        };
        let defaults = serde_json::to_value(Self::default()).map_err(invalid_data)?;
        let mut local_changed = false;
        for (key, value) in known {
            // A stored value this build couldn't read loaded as its default.
            // Unless it has been changed since, leave the stored one alone.
            if self.skipped.contains(&key) && defaults.get(&key) == Some(&value) {
                continue;
            }
            if LOCAL_KEYS.contains(&key.as_str()) {
                root.remove(&key);
                let at_default = defaults.get(&key) == Some(&value);
                let already_held = local_root
                    .as_ref()
                    .is_some_and(|held| held.contains_key(&key));
                // Stay out of `config.local.json` until the user sets the
                // key (or it was already there). An empty Linear email
                // is the default — "owner of the key" — and must not
                // appear just because another local key exists.
                if local_unreadable || (at_default && !already_held) {
                    continue;
                }
                let held = local_root.get_or_insert_with(settings::Object::new);
                if held.get(&key) != Some(&value) {
                    held.insert(key, value);
                    local_changed = true;
                }
                continue;
            }
            match local_root.as_mut() {
                Some(held) if held.contains_key(&key) => {
                    if held.get(&key) != Some(&value) {
                        held.insert(key, value);
                        local_changed = true;
                    }
                }
                _ => {
                    root.insert(key, value);
                }
            }
        }
        // A key that moved elsewhere goes once its value has: until then
        // the file keeps it for the move to read.
        for (key, waiting) in self.moved_keys() {
            if waiting {
                continue;
            }
            root.remove(key);
            if let Some(held) = local_root.as_mut() {
                local_changed |= held.remove(key).is_some();
            }
        }
        settings::write_json(path, &serde_json::Value::Object(root))?;
        if let (true, Some(held)) = (local_changed, local_root) {
            settings::write_json(local, &serde_json::Value::Object(held))?;
        }
        Ok(())
    }

    /// The top-level keys an older release kept that this one keeps
    /// elsewhere, each with whether its value is still waiting to move
    /// ([`Config::adopt_project_keys`]). Never written; a save drops each
    /// one once it is spent.
    fn moved_keys(&self) -> [(&'static str, bool); 15] {
        [
            ("worktree_base_branch", self.worktree_base_branch.is_some()),
            ("worktree_containers", self.worktree_containers.is_some()),
            ("pr_merge_method", self.pr_merge_method.is_some()),
            ("autofix_model", self.autofix_model.is_some()),
            ("autofix_effort", self.autofix_effort.is_some()),
            ("review_account", self.review_account.is_some()),
            ("review_model", self.review_model.is_some()),
            ("review_effort", self.review_effort.is_some()),
            ("claude_model", self.claude_model.is_some()),
            ("claude_effort", self.claude_effort.is_some()),
            ("codex_model", self.codex_model.is_some()),
            ("codex_effort", self.codex_effort.is_some()),
            ("cursor_model", self.cursor_model.is_some()),
            ("cursor_effort", self.cursor_effort.is_some()),
            ("opencode_model", self.opencode_model.is_some()),
        ]
    }

    /// `theme` resolved to the palette the UI draws with.
    pub fn theme(&self) -> crate::theme::Theme {
        crate::theme::Theme::by_name(&self.theme)
    }

    /// The editor the file overlays launch: `ORION_EDITOR` when set,
    /// otherwise fresh ([`crate::editor::command`]).
    pub fn editor_command(&self) -> String {
        crate::editor::command()
    }

    /// The effective registry this config reads, every Claude account
    /// named after who it is signed in as — `a@b.co (Work)`
    /// ([`crate::claude_accounts::label`]) — which is the name every
    /// picker, Settings, onboarding, presets and **Continue on**
    /// show. See [`Config::raw_harness_registry`] for the rows themselves.
    pub fn harness_registry(&self) -> Vec<HarnessDescriptor> {
        let mut all = self.raw_harness_registry();
        let lone = all.iter().filter(|e| e.is_claude_account()).count() < 2;
        for entry in &mut all {
            if let Some(record) = crate::claude_accounts::record_of(entry) {
                entry.label = crate::claude_accounts::label(&entry.label, &record, lone);
            }
        }
        all
    }

    /// The effective registry as launches read it: the compiled-in known
    /// harnesses with the `harnesses` map applied — Claude's extra
    /// accounts (`claude_accounts`) right after it — then map-only new
    /// ids — plus, for built-ins, the legacy per-harness switches
    /// (`claude_enabled`, `codex_enabled`, …) wherever the map stays
    /// silent on them. Every row's model, effort and label are its own
    /// `harnesses.<id>` entry's: one store per harness, a Claude account
    /// included. Labels as written, no email.
    pub fn raw_harness_registry(&self) -> Vec<HarnessDescriptor> {
        let mut all = orion_core::harness::registry(&self.harnesses, &self.claude_accounts);
        for entry in &mut all {
            let switched = self.harnesses.get(&entry.id).and_then(|o| o.enabled);
            if let Some(enabled) = self
                .legacy_enabled(&entry.id)
                .filter(|_| switched.is_none())
            {
                entry.enabled = enabled;
            }
        }
        all
    }

    /// Whether `id` is a `claude_accounts` entry's — an account orion
    /// added, and so one it may remove.
    pub fn is_extra_account(&self, id: &str) -> bool {
        self.claude_accounts.iter().any(|a| a.id.trim() == id)
    }

    /// The legacy switch for a built-in id — `Some(false)` only where the
    /// file switched it off, i.e. where the user said something. Newer
    /// than the table, older than the `harnesses` map.
    fn legacy_enabled(&self, id: &str) -> Option<bool> {
        let enabled = match id {
            "claude" => self.claude_enabled,
            "codex" => self.codex_enabled,
            "cursor" => self.cursor_enabled,
            "opencode" => self.opencode_enabled,
            _ => return None,
        };
        (!enabled).then_some(false)
    }

    /// The effective built-in descriptor `kind` reads as, regardless of
    /// whether the entry is enabled or valid (the picker hides broken
    /// rows; reads degrade gracefully).
    fn builtin_descriptor(&self, kind: AgentKind) -> HarnessDescriptor {
        let id = kind.as_str();
        self.harness_registry()
            .into_iter()
            .find(|entry| entry.id == id)
            .or_else(|| orion_core::harness::builtin(id))
            .expect("every built-in AgentKind describes")
    }

    /// The effective descriptor `(kind, custom)` reads as: the registry
    /// row, or a placeholder under its own name when the registry no
    /// longer names the id, so rows outliving their entry still render.
    pub fn effective_harness(&self, kind: AgentKind, custom: Option<&str>) -> HarnessDescriptor {
        self.effective_harness_by_id(orion_core::harness::registry_id(kind, custom))
    }

    /// The configured default model for new sessions of `kind`, as the
    /// daemon wants it: None = "default" = don't pass the flag.
    pub fn default_model(&self, kind: AgentKind) -> Option<String> {
        // Custom defaults resolve from the entry at the launch site,
        // where the id is known — never through this kind-only helper.
        if kind == AgentKind::Custom {
            return None;
        }
        self.builtin_descriptor(kind)
            .default_model()
            .map(str::to_string)
    }

    /// The configured default effort for new sessions of `kind`, as
    /// [`launch_effort`] reads it off the built-in's row.
    pub fn default_effort(&self, kind: AgentKind) -> Option<String> {
        if kind == AgentKind::Custom {
            return None;
        }
        launch_effort(&self.builtin_descriptor(kind))
    }

    /// Whether the NEW AGENT PICKER offers `kind` at all.
    pub fn kind_enabled(&self, kind: AgentKind) -> bool {
        if kind == AgentKind::Custom {
            // A bare Custom kind is never enabled: entries gate themselves.
            return false;
        }
        self.builtin_descriptor(kind).enabled
    }

    /// The AGENT KINDS the picker lists, in `AgentKind::ALL` order. Empty
    /// only from a hand-edited config: the overlay refuses to switch off
    /// the last one.
    pub fn enabled_kinds(&self) -> Vec<AgentKind> {
        AgentKind::ALL
            .into_iter()
            .filter(|kind| self.kind_enabled(*kind))
            .collect()
    }

    /// Every harness the picker and presets offer, in registry order, as
    /// a session on it stores them ([`HarnessDescriptor::session_kind`]):
    /// `(kind, None)` for built-ins and the default Claude account,
    /// `(Claude, Some(id))` for another, `(Custom, Some(id))` for customs.
    /// Disabled and broken entries are out (broken ones surface in the
    /// Settings with their reason), and so is anything whose program is
    /// missing from PATH. The daemon stays authoritative at launch: it
    /// re-checks through the login shell, which can see shims PATH misses.
    ///
    /// A test that names no PATH ([`with_search_path`]) finds every program
    /// installed, so what a fixture's pickers offer never depends on the
    /// CLIs the machine running it happens to have.
    pub fn offered_harnesses(&self) -> Vec<(AgentKind, Option<String>)> {
        #[cfg(test)]
        if SEARCH_PATH.with(|p| p.borrow().is_none()) {
            return self.offered_harnesses_where(|_| true);
        }
        self.offered_harnesses_where(program_installed)
    }

    /// [`Config::offered_harnesses`] with the "is it installed" check
    /// passed in, so a test can name its own PATH instead of swapping the
    /// process-wide one under every other test's `git`.
    fn offered_harnesses_where(
        &self,
        installed: impl Fn(&str) -> bool,
    ) -> Vec<(AgentKind, Option<String>)> {
        let all = self.harness_registry();
        orion_core::harness::usable(&all)
            .into_iter()
            .filter(|entry| installed(&entry.program))
            .map(HarnessDescriptor::session_kind)
            .collect()
    }

    /// Whether a preset may launch: its harness's switch in Settings,
    /// enabled and valid — always, for one that follows the box, which
    /// runs on a harness the box already launches.
    pub fn preset_harness_usable(&self, preset: &crate::agent_presets::AgentPreset) -> bool {
        if preset.follows_box() {
            return true;
        }
        let id = orion_core::harness::registry_id(preset.kind, preset.custom_harness.as_deref());
        self.harness_registry()
            .iter()
            .find(|entry| entry.id == id)
            .is_some_and(|entry| entry.enabled && entry.problem().is_none())
    }

    /// The effective descriptor for a registry id, or a placeholder under
    /// its own name when the registry no longer names it, so rows
    /// outliving their entry still render.
    pub fn effective_harness_by_id(&self, id: &str) -> HarnessDescriptor {
        if let Some(descriptor) = self
            .harness_registry()
            .into_iter()
            .find(|entry| entry.id == id)
        {
            return descriptor;
        }
        orion_core::harness::placeholder(id)
    }

    /// Where `agent`'s Claude session can be carried on — **Continue on**
    /// another account: `(registry id, label)` for every other enabled
    /// Claude-dialect harness that resumes and keeps its sessions where
    /// orion can see them ([`orion_core::harness::continue_targets`]), in
    /// registry order. Empty for a session off Claude's dialect and an
    /// archived one — neither of which has anything to move. An
    /// account signed in as the session's own email is listed as what it
    /// is — `a@b.co · same account`, whose limit is this one's.
    pub fn continue_targets(&self, agent: &orion_core::Agent) -> Vec<(String, String)> {
        if agent.archived {
            return Vec::new();
        }
        let from = self.effective_harness(agent.kind, agent.custom_harness.as_deref());
        if agent.kind != AgentKind::Claude && !from.claude_like() {
            return Vec::new();
        }
        let all = self.harness_registry();
        let email = crate::claude_accounts::email_of(&from);
        orion_core::harness::continue_targets(&all, &from.id)
            .into_iter()
            .map(|entry| {
                let mut label = entry.display_label().to_string();
                let same = crate::claude_accounts::email_of(entry)
                    .zip(email.as_deref())
                    .is_some_and(|(theirs, ours)| theirs.eq_ignore_ascii_case(ours));
                if same {
                    label.push_str(SAME_ACCOUNT);
                }
                (entry.id.clone(), label)
            })
            .collect()
    }

    /// The rows harness `id` has: Effort only while it offers effort.
    pub fn agent_fields(&self, id: &str) -> &'static [HarnessField] {
        use HarnessField::*;
        match self.effective_harness_by_id(id).effort.offered {
            true => &[Enabled, Model, Effort],
            false => &[Enabled, Model],
        }
    }

    /// Every Claude account in registry order — the default one, built-in
    /// Claude, first; on or off — then **Add account**: the Claude page of
    /// setup, and the accounts in Settings.
    pub fn account_rows(&self) -> Vec<AccountRow> {
        let mut rows: Vec<AccountRow> = self
            .raw_harness_registry()
            .into_iter()
            .filter(HarnessDescriptor::is_claude_account)
            .map(|entry| AccountRow::Account(entry.id))
            .collect();
        rows.push(AccountRow::Add);
        rows
    }

    /// What a Claude account's row says beside its name, in two columns —
    /// the config dir and who it is signed in as — for the onboarding
    /// page, which lists the switches a page before. **Add account** says
    /// what it asks for, and has nothing to be signed in as.
    pub fn account_parts(&self, row: &AccountRow) -> (String, String) {
        match row {
            AccountRow::Add => ("by its email".into(), String::new()),
            AccountRow::Account(id) => match self.account_status(id) {
                Some((_, dir, state)) => (dir, state),
                None => ("n/a".into(), String::new()),
            },
        }
    }

    /// Account `id`'s switch, config dir and sign-in as the rows say them:
    /// `signed in`, `not signed in`, or `same as ~/.claude` when another
    /// account is signed in as its email.
    fn account_status(&self, id: &str) -> Option<(bool, String, String)> {
        let all = self.harness_registry();
        let entry = all.iter().find(|entry| entry.id == id)?;
        let dir = crate::claude_accounts::dir_of(entry)
            .map_or_else(|| "?".into(), |d| crate::claude_accounts::tilde(&d));
        let record = crate::claude_accounts::record_of(entry);
        let state = match record.as_ref().and_then(crate::claude_accounts::state_of) {
            None => "checking…".to_string(),
            Some(crate::claude_accounts::SignIn::Out) => SIGNED_OUT.to_string(),
            Some(crate::claude_accounts::SignIn::As(email)) => {
                let twin = all.iter().find(|other| {
                    other.id != entry.id
                        && crate::claude_accounts::email_of(other)
                            .is_some_and(|e| e.eq_ignore_ascii_case(&email))
                });
                match twin.and_then(crate::claude_accounts::dir_of) {
                    Some(other) => format!("same as {}", crate::claude_accounts::tilde(&other)),
                    None => SIGNED_IN.to_string(),
                }
            }
        };
        Some((entry.enabled, dir, state))
    }

    /// The hint under an account: which account it is and where
    /// it lives — the keys line under it says what its keys do.
    pub fn account_hint(&self, row: &AccountRow) -> String {
        let id = match row {
            AccountRow::Add => {
                let from = crate::claude_accounts::default_dir(self)
                    .map_or_else(|| "~/.claude".into(), |d| crate::claude_accounts::tilde(&d));
                return format!(
                    "Another Claude account: type its email and sign in. It shares {from}'s \
                     CLAUDE.md, settings and skills; its login and history are its own"
                );
            }
            AccountRow::Account(id) => id,
        };
        let entry = self.effective_harness_by_id(id);
        let dir = crate::claude_accounts::dir_of(&entry)
            .map_or_else(|| "?".into(), |d| crate::claude_accounts::tilde(&d));
        let links = match self.link_browser(id) {
            None => "the default browser".to_string(),
            browser => crate::open_url::label(browser),
        };
        let what = if AgentKind::parse(id) == Some(AgentKind::Claude) {
            format!("The default account, in Claude Code's own {dir}")
        } else if self.is_extra_account(id) {
            format!("{id}, in {dir}")
        } else {
            format!("config.json's harnesses entry {id}, in {dir} — edit the file to remove it")
        };
        format!(
            "{what}. Signing in as someone else keeps its sessions. Links from them open in {links}"
        )
    }

    /// The warning lines under the accounts: a
    /// `claude_accounts` entry the registry left out, and why — a hand
    /// edit's — then one block per email two or more accounts are signed
    /// in as.
    pub fn account_notes(&self) -> Vec<String> {
        let same = crate::claude_accounts::same_account_groups(&self.harness_registry())
            .into_iter()
            .flat_map(|(email, dirs)| crate::claude_accounts::same_account_warning(&email, &dirs));
        self.left_out_accounts().into_iter().chain(same).collect()
    }

    /// Every `claude_accounts` entry the registry left out, and why: a hand
    /// edit's.
    pub fn left_out_accounts(&self) -> Vec<String> {
        let all = self.harness_registry();
        self.claude_accounts
            .iter()
            .filter(|account| {
                !all.iter().any(|entry| {
                    entry.id == account.id.trim()
                        && entry.pinned_claude_config_dir() == Some(account.dir())
                })
            })
            .map(|account| {
                let why = account.problem().unwrap_or_else(|| {
                    format!("Claude account id `{}` is taken", account.id.trim())
                });
                format!("⚠ claude_accounts: {why} — left out")
            })
            .collect()
    }

    /// The value an agent's row shows.
    pub fn agent_value(&self, id: &str, field: HarnessField) -> String {
        let descriptor = self.effective_harness_by_id(id);
        match field {
            HarnessField::Enabled => on_off(descriptor.enabled).into(),
            HarnessField::Model => {
                let raw = descriptor.model.default.clone();
                crate::config::model_row_label(&raw, descriptor.model.catalog)
            }
            HarnessField::Effort => {
                let choices = effort_choices_in(
                    &descriptor,
                    descriptor.default_model().map(str::to_string).as_deref(),
                );
                if choices.is_empty() {
                    "n/a".into()
                } else {
                    descriptor.effort.default.clone()
                }
            }
        }
    }

    /// The browser links from account `id`'s sessions open in
    /// (`harnesses.<id>.browser`); None is the default one.
    pub fn link_browser(&self, id: &str) -> Option<&orion_core::harness::LinkBrowser> {
        self.harnesses.get(id)?.browser.as_ref()
    }

    /// Write account `id`'s [`Config::link_browser`]; None puts the
    /// default back.
    pub fn set_link_browser(
        &mut self,
        id: &str,
        browser: Option<orion_core::harness::LinkBrowser>,
    ) {
        if browser.is_none() && !self.harnesses.contains_key(id) {
            return;
        }
        self.harness_override_mut(id).browser = browser;
    }

    /// The hint an Accounts harness row shows: what the row edits, with the
    /// entry's problem appended while it is broken.
    pub fn agent_hint(&self, id: &str, field: HarnessField) -> String {
        let descriptor = self.effective_harness_by_id(id);
        let label = descriptor.display_label();
        let mut hint = match field {
            HarnessField::Enabled => format!(
                "Offer {label} when you start an agent (off hides it; its running agents keep running)"
            ),
            HarnessField::Model => match descriptor.model.catalog {
                Some(orion_core::harness::HarnessCatalog::Claude) => format!(
                    "Default {label} model family (opus · latest, sonnet, haiku); full ids only if Claude Code's availableModels or config.json claude_models lists them"
                ),
                Some(orion_core::harness::HarnessCatalog::Cursor) => format!(
                    "Default model family for new {label} sessions; rows follow cursor-agent --list-models"
                ),
                Some(orion_core::harness::HarnessCatalog::Codex) => format!(
                    "Default model for new {label} sessions; rows follow codex debug models"
                ),
                None => format!("Default model for new {label} sessions (default = CLI's pick)"),
            },
            HarnessField::Effort => {
                if descriptor.compose_model_effort {
                    format!(
                        "Effort (and -fast) variant of the chosen {label} model; n/a while it is default or auto"
                    )
                } else if let Some(flag) = descriptor.effort.flag.as_deref() {
                    format!("Default reasoning effort ({flag}) for new {label} sessions")
                } else if let (Some(flag), Some(key)) = (
                    descriptor.effort.config_flag.as_deref(),
                    descriptor.effort.config_key.as_deref(),
                ) {
                    format!("Default reasoning effort ({flag} {key}=) for new {label} sessions")
                } else {
                    format!("Reserved until the {label} CLI documents a reasoning flag (default = unset)")
                }
            }
        };
        if let Some(problem) = descriptor.problem() {
            hint.push_str(&format!(" — broken: {problem}"));
        }
        hint
    }

    /// Switch harness `id` on or off.
    pub fn toggle_harness(&mut self, id: &str) {
        let enabled = self.effective_harness_by_id(id).enabled;
        self.set_harness_enabled(id, !enabled);
    }

    /// What harness `id`'s Model or Effort row can be set to: the rows the
    /// pickers offer. No efforts while its model has none.
    pub fn agent_choices(&self, id: &str, field: HarnessField) -> Vec<Choice> {
        let descriptor = self.effective_harness_by_id(id);
        match field {
            HarnessField::Enabled => Vec::new(),
            HarnessField::Model => model_choices_in(&descriptor)
                .iter()
                .map(|m| Choice::new(m, model_row_label(m, descriptor.model.catalog)))
                .collect(),
            HarnessField::Effort => effort_choices_in(&descriptor, descriptor.default_model())
                .iter()
                .map(|e| Choice::plain(e))
                .collect(),
        }
    }

    /// Set harness `id`'s Model or Effort row to one of its
    /// [`Config::agent_choices`]. A composing harness refits its effort
    /// against the new model, so the row never holds an id the CLI would
    /// refuse.
    pub fn choose_agent(&mut self, id: &str, field: HarnessField, word: &str) {
        match field {
            HarnessField::Enabled => {}
            HarnessField::Effort => self.set_harness_effort(id, word.to_string()),
            HarnessField::Model => {
                self.set_harness_model(id, word.to_string());
                let descriptor = self.effective_harness_by_id(id);
                if !descriptor.compose_model_effort {
                    return;
                }
                let choices = effort_choices_in(&descriptor, Some(word));
                if !fits(&descriptor.effort.default, &choices) {
                    let fitted = fit_effort_in(&descriptor, Some(word), None)
                        .unwrap_or_else(|| DEFAULT_CHOICE.into());
                    self.set_harness_effort(id, fitted);
                }
            }
        }
    }

    /// The Effort row in Settings for harness `id`, set to `effort` —
    /// what Cycle effort writes as it steps the new-agent box, so the next
    /// box starts where this one was left. Only an effort the harness's
    /// default model offers (a Cursor box on another family steps itself
    /// alone); false when nothing changed.
    pub fn set_agent_effort(&mut self, id: &str, effort: &str) -> bool {
        let descriptor = self.effective_harness_by_id(id);
        let choices = effort_choices_in(&descriptor, descriptor.default_model());
        if !fits(effort, &choices) || descriptor.effort.default.eq_ignore_ascii_case(effort) {
            return false;
        }
        self.set_harness_effort(id, effort.to_string());
        true
    }

    /// Write an Enabled toggle: the `harnesses` map where it speaks, else
    /// the legacy layer (the built-in switch, the account's own).
    fn set_harness_enabled(&mut self, id: &str, enabled: bool) {
        if self.harnesses.get(id).and_then(|o| o.enabled).is_some() {
            self.harness_override_mut(id).enabled = Some(enabled);
            return;
        }
        if orion_core::harness::builtin(id).is_some() {
            self.set_legacy_enabled(id, enabled);
            return;
        }
        if let Some(account) = self
            .claude_accounts
            .iter_mut()
            .find(|account| account.id.trim() == id)
        {
            account.enabled = enabled;
            return;
        }
        self.harness_override_mut(id).enabled = Some(enabled);
    }

    /// Write a Model default: `harnesses.<id>.model_default`, the one
    /// place a harness's — a Claude account's — model lives.
    fn set_harness_model(&mut self, id: &str, model: String) {
        self.harness_override_mut(id).model_default = Some(model);
    }

    /// Write an Effort default: `harnesses.<id>.effort_default`.
    fn set_harness_effort(&mut self, id: &str, effort: String) {
        self.harness_override_mut(id).effort_default = Some(effort);
    }

    /// The `harnesses` map entry for `id`, created when absent.
    fn harness_override_mut(&mut self, id: &str) -> &mut orion_core::harness::HarnessOverride {
        self.harnesses.entry(id.to_string()).or_default()
    }

    fn set_legacy_enabled(&mut self, id: &str, enabled: bool) {
        match id {
            "claude" => self.claude_enabled = enabled,
            "codex" => self.codex_enabled = enabled,
            "cursor" => self.cursor_enabled = enabled,
            "opencode" => self.opencode_enabled = enabled,
            _ => self.harness_override_mut(id).enabled = Some(enabled),
        }
    }

    /// The AGENT KIND the QUICK PROMPT launches: the `quick_prompt_kind`
    /// setting, stepped on to the first enabled kind when that harness has
    /// been switched off in Settings since it was chosen (an
    /// unreadable name, or a hand-edited config with every harness off,
    /// reads as Claude — the same default the picker starts from).
    pub fn quick_prompt_kind(&self) -> AgentKind {
        let configured = AgentKind::parse(&self.quick_prompt_kind).unwrap_or_default();
        if self.kind_enabled(configured) {
            return configured;
        }
        self.enabled_kinds().first().copied().unwrap_or(configured)
    }

    /// The harness the QUICK PROMPT launches, as a picker row names one:
    /// `(kind, None)` for a built-in ([`Config::quick_prompt_kind`]), and
    /// `(Claude, Some(id))` while `quick_prompt_kind` names another CLAUDE
    /// ACCOUNT that is on and launches — so `⌘N` can start on any
    /// account. One switched off or gone since steps aside as a built-in
    /// does, and an older build reading the id falls back to Claude.
    pub fn quick_prompt_harness(&self) -> (AgentKind, Option<String>) {
        let name = self.quick_prompt_kind.trim();
        if AgentKind::parse(name).is_some() {
            return (self.quick_prompt_kind(), None);
        }
        self.raw_harness_registry()
            .iter()
            .find(|entry| {
                entry.id == name
                    && entry.enabled
                    && entry.problem().is_none()
                    && entry.is_claude_account()
            })
            .map(HarnessDescriptor::session_kind)
            .unwrap_or_else(|| (self.quick_prompt_kind(), None))
    }

    /// What **New agents on** can name: every built-in harness by the name
    /// the file stores, with the other CLAUDE ACCOUNTS — by registry id —
    /// right after `claude`.
    pub fn quick_prompt_choices(&self) -> Vec<String> {
        let accounts: Vec<String> = self
            .raw_harness_registry()
            .into_iter()
            .filter(|entry| entry.is_claude_account() && AgentKind::parse(&entry.id).is_none())
            .map(|entry| entry.id)
            .collect();
        let mut out = Vec::new();
        for name in agent_kind_names() {
            let claude = name == AgentKind::Claude.as_str();
            out.push(name);
            if claude {
                out.extend(accounts.iter().cloned());
            }
        }
        out
    }

    /// What the AUTOFIX agent launches on when it does not run on the pull
    /// request's own agent: the harness the **PR autofix** SYSTEM PRESET
    /// pins, while that is on, else the factory account — the default
    /// agent's unless Settings › Factory names one
    /// (`automations::account::harness`) — at the preset's model and
    /// effort, each falling back to that harness's own default when unset
    /// or not offered there (the harness changed since it was picked), and
    /// the effort fitted to the model, as every launch surface does.
    /// `(kind, custom, model, effort)`.
    pub fn autofix_launch(
        &self,
        preset: &AgentPreset,
    ) -> (AgentKind, Option<String>, Option<String>, Option<String>) {
        let (kind, custom) = match self.autofix_pins(preset) {
            true => (preset.kind, preset.custom_harness.clone()),
            false => crate::automations::account::harness(self),
        };
        let descriptor = self.effective_harness(kind, custom.as_deref());
        let model = picked(
            preset.model.as_deref().unwrap_or_default(),
            &model_choices_in(&descriptor),
        )
        .or_else(|| descriptor.default_model().map(str::to_string));
        let effort = picked(
            preset.effort.as_deref().unwrap_or_default(),
            &effort_choices_in(&descriptor, model.as_deref()),
        )
        .or_else(|| descriptor.default_effort().map(str::to_string));
        let effort = fit_effort_in(&descriptor, model.as_deref(), effort);
        (kind, custom, model, effort)
    }

    /// Whether the **PR autofix** preset pins a harness that can launch:
    /// then the agent runs on it, not on the pull request's own.
    pub fn autofix_pins(&self, preset: &AgentPreset) -> bool {
        !preset.follows_box() && self.preset_harness_usable(preset)
    }

    /// The Claude account the WEEK IN REVIEW is written through: `pinned`
    /// — the **Week review** SYSTEM PRESET's harness id — when that is a
    /// Claude account that is on, else the default agent's when that is
    /// one ([`Config::quick_prompt_harness`]), else the first Claude
    /// account that is on. None with no Claude account on at all.
    pub fn review_account(&self, pinned: &str) -> Option<HarnessDescriptor> {
        let all = self.harness_registry();
        let on = claude_accounts_on(&all);
        let (kind, custom) = self.quick_prompt_harness();
        let default_agent = orion_core::harness::registry_id(kind, custom.as_deref());
        let chosen = [pinned.trim(), default_agent]
            .into_iter()
            .find_map(|id| on.iter().find(|entry| entry.id == id))
            .or(on.first())
            .map(|entry| (*entry).clone());
        chosen
    }

    /// Carry what an older release kept in this file for the agents orion
    /// starts itself onto their SYSTEM PRESETS in `presets`, which
    /// [`crate::agent_presets::ensure_system`] has seeded: the autofix
    /// agent's fallback model and effort onto **PR autofix**; the week
    /// review's account, model and effort onto **Week review** — an
    /// account the old key named pinned as it resolves now, so the review
    /// goes on being written where it was; an empty one meant the default
    /// agent's, which is what the preset following the box already does.
    /// The old keys are spent, and the next save drops them. Whether any
    /// were there to move.
    pub fn move_into_presets(&mut self, presets: &mut [AgentPreset]) -> bool {
        use crate::agent_presets::SystemPreset;
        let (model, effort) = (self.autofix_model.take(), self.autofix_effort.take());
        let autofix = model.is_some() || effort.is_some();
        if let Some(preset) = presets
            .iter_mut()
            .find(|p| autofix && p.system == Some(SystemPreset::PrAutofix))
        {
            // The preset's own model and effort meant nothing to autofix
            // before: the old keys' are what it ran at.
            if let Some(model) = model {
                preset.model = non_default(&model);
            }
            if let Some(effort) = effort {
                preset.effort = non_default(&effort);
            }
        }
        let (account, model, effort) = (
            self.review_account.take(),
            self.review_model.take(),
            self.review_effort.take(),
        );
        let review = account.is_some() || model.is_some() || effort.is_some();
        // Only the account it named, while it is still one: a fallback
        // would pin whatever stood in for it today.
        let through = account
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .and_then(|id| self.review_account(id).filter(|entry| entry.id == id));
        if let Some(preset) = presets
            .iter_mut()
            .find(|p| review && p.system == Some(SystemPreset::WeekReview))
        {
            if let Some(entry) = through {
                (preset.kind, preset.custom_harness) = entry.session_kind();
                preset.follow_box = Some(false);
            }
            if let Some(model) = model.as_deref().and_then(non_default) {
                preset.model = Some(model);
            }
            if let Some(effort) = effort.as_deref().and_then(non_default) {
                preset.effort = Some(effort);
            }
        }
        autofix || review
    }

    /// Hotkeys as the event loop dispatches them: defaults with this
    /// config's overrides applied.
    pub fn keymap(&self) -> crate::keymap::Keymap {
        crate::keymap::Keymap::from_overrides(&self.keybindings)
    }

    /// The settings of the project checked out at `repo_path`: its
    /// `projects` entry, else the defaults every project without one gets.
    pub fn project(&self, repo_path: &Path) -> ProjectSettings {
        self.projects.get(repo_path).cloned().unwrap_or_default()
    }

    /// Store `settings` as the entry of the project at `repo_path`. An
    /// entry that says nothing the defaults don't is dropped rather than
    /// written, so `projects` names only the projects set up differently
    /// — and a project turned back to match the rest leaves no trace.
    pub fn set_project(&mut self, repo_path: &Path, settings: ProjectSettings) {
        if settings == ProjectSettings::default() {
            self.projects.remove(repo_path);
        } else {
            self.projects.insert(repo_path.to_path_buf(), settings);
        }
    }

    /// The branch the project at `repo_path` works from: its **Base
    /// branch**, else origin's `dev` when it has one ([`auto_base`]), else
    /// empty — origin's default branch, which
    /// `commit_list::resolve_base` reads. Everything but the setting's own
    /// row and prompt asks this, so all of orion agrees with the DAEMON on
    /// what `auto` is.
    pub fn base_branch(&self, repo_path: &Path) -> String {
        match self.project(repo_path).base_branch.trim() {
            "" => auto_base(repo_path).unwrap_or_default().to_string(),
            name => name.to_string(),
        }
    }

    /// The stored text of a typed project's row for the project at
    /// `repo_path`.
    pub fn project_text_value(&self, repo_path: &Path, kind: SettingKind) -> String {
        self.project(repo_path).text_value(kind)
    }

    /// Write a typed project's row for the project at `repo_path`.
    /// False for a row that is not a typed project row.
    pub fn set_project_text(&mut self, repo_path: &Path, kind: SettingKind, value: &str) -> bool {
        self.edit_project(repo_path, |settings| settings.set_text(kind, value))
    }

    /// Switch a project's on/off row for the project at `repo_path`.
    pub fn toggle_project(&mut self, repo_path: &Path, kind: SettingKind) {
        // Stored only where it differs from what the checkout implies.
        let implied = crate::knowledge::harvested_here(repo_path);
        self.edit_project(repo_path, |settings| {
            match kind {
                SettingKind::Knowledge => {
                    let next = !settings.knowledge.unwrap_or(implied);
                    settings.knowledge = (next != implied).then_some(next);
                }
                SettingKind::TakeawaysLink => settings.takeaways = !settings.takeaways,
                _ => return false,
            }
            true
        });
    }

    /// Set what deleting a worktree of the project at `repo_path` does to
    /// its containers ([`ProjectSettings::set_containers`]).
    pub fn set_containers(&mut self, repo_path: &Path, word: &str) {
        self.edit_project(repo_path, |settings| {
            settings.set_containers(word);
            true
        });
    }

    /// Whether **Learn from merged PRs** is on for the project checked out
    /// at `repo_path`.
    pub fn knowledge_on(&self, repo_path: &Path) -> bool {
        self.project(repo_path).knowledge_on(repo_path)
    }

    /// Apply `edit` to the entry of the project at `repo_path` and store
    /// it, when `edit` says it applied.
    fn edit_project(
        &mut self,
        repo_path: &Path,
        edit: impl FnOnce(&mut ProjectSettings) -> bool,
    ) -> bool {
        let mut settings = self.project(repo_path);
        if !edit(&mut settings) {
            return false;
        }
        self.set_project(repo_path, settings);
        true
    }

    /// Hand each project the settings an older release kept once for all
    /// of them — `worktree_base_branch`, `worktree_containers` and
    /// `pr_merge_method` — so a project that has no value of its own goes
    /// on starting worktrees where it did, deleting them does what it did,
    /// and its merge form opens on the method it did. `repos` is every
    /// project the tree holds; the ones `projects` names are taken too.
    /// The old keys are spent after, and the next save drops them from
    /// the file. They wait while the tree names no project — an empty
    /// snapshot says nothing about which there are — and while `projects`
    /// is a map this build can't read, which a save would write over.
    /// Whether anything moved.
    pub fn adopt_project_keys(&mut self, repos: &[PathBuf]) -> bool {
        if repos.is_empty() || self.skipped.contains("projects") {
            return false;
        }
        let mut every: BTreeSet<PathBuf> = self.projects.keys().cloned().collect();
        every.extend(repos.iter().cloned());
        let base = self.worktree_base_branch.take();
        let containers = self.worktree_containers.take();
        let merge = self.pr_merge_method.take();
        if base.is_none() && containers.is_none() && merge.is_none() {
            return false;
        }
        let base = base.unwrap_or_default();
        let base = base.trim();
        let containers = containers
            .map(|word| WorktreeContainers::parse(&word))
            .filter(|policy| *policy != WorktreeContainers::Off);
        let merge = merge.map(|word| crate::pr_actions::MergeMethod::parse(&word));
        for repo in every {
            let mut settings = self.project(&repo);
            if settings.base_branch.is_empty() {
                settings.base_branch = base.to_string();
            }
            if let Some(policy) = containers.filter(|_| settings.worktree_containers.is_empty()) {
                settings.worktree_containers = policy.as_str().to_string();
            }
            if let Some(method) = merge.filter(|_| settings.merge_method.is_empty()) {
                settings.set_merge_method(method);
            }
            self.set_project(&repo, settings);
        }
        true
    }

    /// The method the merge form of the project at `repo_path` opens on:
    /// the one its last merge took, squash before its first.
    pub fn merge_method(&self, repo_path: &Path) -> crate::pr_actions::MergeMethod {
        crate::pr_actions::MergeMethod::parse(&self.project(repo_path).merge_method)
    }

    /// Remember `method` as the one the project at `repo_path` merges by.
    pub fn remember_merge_method(
        &mut self,
        repo_path: &Path,
        method: crate::pr_actions::MergeMethod,
    ) {
        self.edit_project(repo_path, |settings| {
            settings.set_merge_method(method);
            true
        });
    }

    /// The overlay's label for `kind`. A project's row read here shows
    /// the fallback — the overlay reads the selected project's through
    /// [`Config::project`] instead.
    pub fn value_label(&self, kind: SettingKind) -> String {
        match kind {
            SettingKind::FollowNewSession => on_off(self.follow_new_session).into(),
            SettingKind::OutsideEditor => crate::outside_editor::row_label(&self.outside_editor),
            SettingKind::IdleStackStop => match self.stacks.idle_stop.trim() {
                "" | "0" => "off".into(),
                span => span.to_ascii_lowercase(),
            },
            SettingKind::DoneSound => self.done_sound.clone(),
            SettingKind::FeedbackSound => self.feedback_sound.clone(),
            SettingKind::Theme => self.theme.clone(),
            SettingKind::Animations => on_off(self.animations).into(),
            SettingKind::Spotify => on_off(self.spotify).into(),
            SettingKind::Dictation => on_off(self.dictation).into(),
            SettingKind::DictationMic => crate::dictation::mic_or_auto(&self.dictation_mic).into(),
            // An account reads as the name it goes by, with its email.
            SettingKind::QuickPromptKind => self
                .effective_harness_by_id(&self.chosen(kind))
                .display_label()
                .to_string(),
            // A project row with no project to speak of: what one without
            // an entry would show. The Linear key is the app's to tell
            // (`linear::key_status`), not the file's.
            SettingKind::BaseBranch
            | SettingKind::WorktreeContainers
            | SettingKind::LinearKey
            | SettingKind::TakeawaysLink
            | SettingKind::Knowledge
            | SettingKind::About => ProjectSettings::default().value_label(kind),
            SettingKind::Connection(_) => NOT_CONNECTED.into(),
            SettingKind::MicrosoftFooterMeeting => on_off(self.microsoft.footer_meeting).into(),
            SettingKind::MicrosoftTakeaways => on_off(self.microsoft.takeaways).into(),
            SettingKind::MicrosoftEveryMeeting => {
                on_off(self.microsoft.takeaways_every_meeting).into()
            }
            SettingKind::Away(field) => self.away_value(field),
            SettingKind::Slack(field) => self.slack_value(field),
            SettingKind::CodeReviews => on_off(self.inbox.code_reviews).into(),
            SettingKind::LinearMentions => on_off(self.inbox.linear_mentions).into(),
        }
    }

    /// An AWAY AND PHONE row's value.
    fn away_value(&self, field: AwayField) -> String {
        let away = &self.away;
        match field {
            AwayField::ScreenLock => on_off(away.screen_lock).into(),
            AwayField::Idle => idle_label(away.idle_minutes),
            AwayField::ByHand => crate::keymap::Keymap::from_overrides(&self.keybindings)
                .first(crate::keymap::Action::AwayToggle)
                .map_or_else(|| "unbound".into(), |chord| chord.display()),
            AwayField::Phone => away.phone_label(),
            AwayField::Quiet => away.quiet_label(),
        }
    }

    /// A SLACK row's value.
    fn slack_value(&self, field: SlackField) -> String {
        let slack = &self.slack;
        let list = |items: &[String]| match items.is_empty() {
            true => "none".to_string(),
            false => items.join(", "),
        };
        match field {
            SlackField::Dms => if slack.dms { "every message" } else { "off" }.into(),
            SlackField::Mentions => if slack.mentions {
                "every channel"
            } else {
                "off"
            }
            .into(),
            SlackField::Threads => if slack.threads { "new replies" } else { "off" }.into(),
            SlackField::Channels => list(&slack.channels),
            SlackField::Keywords => list(&slack.keywords),
            SlackField::Banner => slack.banner.label().into(),
        }
    }

    /// A typed top-level row's value as its prompt opens on it: what the
    /// file holds, not its display label.
    pub fn text_value(&self, kind: SettingKind) -> String {
        match kind {
            SettingKind::Away(AwayField::Quiet) => match &self.away.quiet {
                Some(_) => self.away.quiet_label(),
                None => String::new(),
            },
            SettingKind::Slack(SlackField::Channels) => self.slack.channels.join(", "),
            SettingKind::Slack(SlackField::Keywords) => self.slack.keywords.join(", "),
            _ => String::new(),
        }
    }

    /// Write a typed top-level row (`SettingKind::is_text`, not a
    /// project's). The error is the line to show; nothing changed then.
    pub fn set_text(&mut self, kind: SettingKind, value: &str) -> Result<(), String> {
        let items = || -> Vec<String> {
            value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect()
        };
        match kind {
            SettingKind::Away(AwayField::Quiet) => {
                self.away.quiet = orion_core::away::parse_quiet(value)?;
            }
            SettingKind::Slack(SlackField::Channels) => {
                self.slack.channels = items()
                    .into_iter()
                    .map(|c| format!("#{}", c.trim_start_matches('#')))
                    .collect();
            }
            SettingKind::Slack(SlackField::Keywords) => self.slack.keywords = items(),
            _ => {}
        }
        Ok(())
    }

    /// Switch an on/off row ([`SettingKind::is_toggle`]), but a project's:
    /// that is [`Config::toggle_project`].
    pub fn toggle(&mut self, kind: SettingKind) {
        let on = match kind {
            SettingKind::FollowNewSession => &mut self.follow_new_session,
            SettingKind::Animations => &mut self.animations,
            SettingKind::Spotify => &mut self.spotify,
            SettingKind::Dictation => &mut self.dictation,
            SettingKind::MicrosoftFooterMeeting => &mut self.microsoft.footer_meeting,
            SettingKind::MicrosoftTakeaways => &mut self.microsoft.takeaways,
            SettingKind::MicrosoftEveryMeeting => &mut self.microsoft.takeaways_every_meeting,
            SettingKind::Away(AwayField::ScreenLock) => &mut self.away.screen_lock,
            SettingKind::Slack(SlackField::Dms) => &mut self.slack.dms,
            SettingKind::Slack(SlackField::Mentions) => &mut self.slack.mentions,
            SettingKind::Slack(SlackField::Threads) => &mut self.slack.threads,
            SettingKind::CodeReviews => &mut self.inbox.code_reviews,
            SettingKind::LinearMentions => &mut self.inbox.linear_mentions,
            _ => return,
        };
        *on = !*on;
    }

    /// Everything a row picked from a list can be set to; empty for a row
    /// that is not one.
    pub fn choices(&self, kind: SettingKind) -> Vec<Choice> {
        let plain = |words: &[&str]| words.iter().map(|w| Choice::plain(w)).collect();
        match kind {
            SettingKind::OutsideEditor => {
                let places = crate::outside_editor::Places::here();
                crate::outside_editor::CHOICES
                    .iter()
                    .map(|w| Choice::new(*w, crate::outside_editor::value_label(w, &places)))
                    .collect()
            }
            SettingKind::IdleStackStop => plain(IDLE_STOP_CHOICES),
            SettingKind::DoneSound | SettingKind::FeedbackSound => plain(SOUNDS),
            SettingKind::Theme => plain(crate::theme::THEMES),
            SettingKind::DictationMic => crate::dictation::mic_choices()
                .iter()
                .map(|mic| Choice::plain(mic))
                .collect(),
            SettingKind::QuickPromptKind => self
                .quick_prompt_choices()
                .iter()
                .map(|id| (id, self.effective_harness_by_id(id)))
                .filter(|(_, entry)| entry.enabled)
                .map(|(id, entry)| Choice::new(id, entry.display_label()))
                .collect(),
            SettingKind::WorktreeContainers => WORKTREE_CONTAINERS
                .iter()
                .map(|w| Choice::new(*w, containers_label(WorktreeContainers::parse(w))))
                .collect(),
            SettingKind::Away(AwayField::Idle) => AWAY_IDLE_MINUTES
                .iter()
                .map(|m| Choice::new(m.to_string(), idle_label(*m)))
                .collect(),
            SettingKind::Away(AwayField::Phone) => PHONE_CHOICES
                .iter()
                .map(|kinds| Choice::plain(&phone_words(kinds)))
                .collect(),
            SettingKind::Slack(SlackField::Banner) => BannerWhen::ALL
                .iter()
                .map(|when| Choice::plain(when.label()))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The [`Choice::word`] a row picked from a list holds now; a
    /// project's is its own to tell ([`ProjectSettings::containers`]).
    pub fn chosen(&self, kind: SettingKind) -> String {
        match kind {
            SettingKind::OutsideEditor => {
                crate::outside_editor::Choice::parse(&self.outside_editor)
                    .as_str()
                    .into()
            }
            SettingKind::QuickPromptKind => {
                let (kind, custom) = self.quick_prompt_harness();
                orion_core::harness::registry_id(kind, custom.as_deref()).into()
            }
            SettingKind::Away(AwayField::Idle) => self.away.idle_minutes.to_string(),
            kind => self.value_label(kind),
        }
    }

    /// Set a row picked from a list to one of its [`Config::choices`], by
    /// its word.
    pub fn choose(&mut self, kind: SettingKind, word: &str) {
        match kind {
            SettingKind::OutsideEditor => {
                self.outside_editor = word.into();
                crate::outside_editor::forget_hint_name();
            }
            SettingKind::IdleStackStop => self.stacks.idle_stop = word.into(),
            SettingKind::DoneSound => self.done_sound = word.into(),
            SettingKind::FeedbackSound => self.feedback_sound = word.into(),
            SettingKind::Theme => self.theme = word.into(),
            SettingKind::DictationMic => self.dictation_mic = word.into(),
            SettingKind::QuickPromptKind => self.quick_prompt_kind = word.into(),
            SettingKind::Away(AwayField::Idle) => {
                self.away.idle_minutes = word.parse().unwrap_or(self.away.idle_minutes);
            }
            SettingKind::Away(AwayField::Phone) => {
                if let Some(kinds) = PHONE_CHOICES.iter().find(|k| phone_words(k) == word) {
                    self.away.phone = kinds.to_vec();
                }
            }
            SettingKind::Slack(SlackField::Banner) => {
                if let Some(when) = BannerWhen::ALL.iter().find(|w| w.label() == word) {
                    self.slack.banner = *when;
                }
            }
            _ => {}
        }
    }
}

/// One thing a row picked from a list can be set to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What picks it: mostly the word its key in the file holds.
    pub word: String,
    /// What it reads as.
    pub label: String,
}

impl Choice {
    pub fn new(word: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            word: word.into(),
            label: label.into(),
        }
    }

    /// One that reads as its word.
    pub fn plain(word: &str) -> Self {
        Self::new(word, word)
    }
}

/// What `kinds` going to the phone reads as.
fn phone_words(kinds: &[PhoneKind]) -> String {
    orion_core::away::AwaySettings {
        phone: kinds.to_vec(),
        ..Default::default()
    }
    .phone_label()
}

/// What the TUI plays for a status edge — the `done_sound` or
/// `feedback_sound` SETTING resolved against where the TUI is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sound {
    /// The terminal BEL (`\x07`), written through the attached terminal,
    /// which decides whether that is a sound, a flash, or a dock bounce.
    Bell,
    /// A sound file to hand to `afplay`.
    File(PathBuf),
}

impl Config {
    /// The sound to play for an unseen finish, or `None` for silence —
    /// which also stands down the `<session> finished` desktop
    /// notification. A named system sound only resolves to its file on a
    /// local terminal, and when the file exists — over ssh `afplay` would
    /// ring the *remote* box, so the bell stands in there, as it does for a
    /// name the sound folder doesn't hold.
    pub fn done_sound(&self) -> Option<Sound> {
        resolve_sound(&self.done_sound, orion_core::host::is_remote_session())
    }

    /// The sound to play when a turn stops to ask the user or dies
    /// mid-turn, or `None` for silence — which also stands down their
    /// desktop notifications, since
    /// `feedback_sound` is the one switch for both. Same fallbacks as
    /// [`Config::done_sound`].
    pub fn feedback_sound(&self) -> Option<Sound> {
        resolve_sound(&self.feedback_sound, orion_core::host::is_remote_session())
    }
}

fn resolve_sound(configured: &str, remote: bool) -> Option<Sound> {
    let name = configured.trim();
    if name.is_empty() || name.eq_ignore_ascii_case("off") {
        return None;
    }
    if name.eq_ignore_ascii_case("bell") || remote {
        return Some(Sound::Bell);
    }
    // A sound name is a bare file stem; anything else (a path, a dot) is
    // not one, and the bell covers the typo.
    if !name.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Some(Sound::Bell);
    }
    let path = Path::new(MACOS_SOUNDS_DIR).join(format!("{name}.aiff"));
    if path.is_file() {
        Some(Sound::File(path))
    } else {
        Some(Sound::Bell)
    }
}

/// `base_fetch` when nothing says otherwise: a project's origin is
/// fetched again on a visit once its last fetch is half an hour old.
pub const DEFAULT_BASE_FETCH: &str = "30m";

impl Config {
    /// How old a project's last BASE SYNC may be when it is visited before
    /// it is fetched again; None when `base_fetch` is `off`. A value that
    /// doesn't read is the default, with a warning
    /// ([`orion_core::settings::span_or_default`]).
    pub fn base_fetch_after(&self) -> Option<Duration> {
        orion_core::settings::span_or_default(&self.base_fetch, DEFAULT_BASE_FETCH, "base_fetch")
    }
}

/// The branch the project at `repo` works from, as the file says now (THE
/// CONFIG CACHE, [`Config::base_branch`]): empty for origin's default
/// branch, and with no project to say.
pub fn base_branch_of(repo: Option<&Path>) -> String {
    repo.map(|repo| Config::cached().base_branch(repo))
        .unwrap_or_default()
}

/// Whether `branch` is the [`base_branch_of`] the project at `repo`. The
/// event loop asks after most turns, so the ref files are read only for a
/// branch `auto` could pick.
pub fn is_base_branch(repo: &Path, branch: &str) -> bool {
    let own = Config::cached().project(repo);
    match own.base_branch.trim() {
        "" => branch == orion_core::AUTO_BASE && auto_base(repo).is_some(),
        set => branch == set,
    }
}

/// `dev`, when the repo at `repo` has it on origin as last fetched: what
/// **Base branch** `auto` picks before origin's default. Read from the ref
/// files, no process.
fn auto_base(repo: &Path) -> Option<&'static str> {
    auto_base_in(&crate::git_refs::dirs(repo)?)
}

/// [`auto_base`], its git directories found.
fn auto_base_in(dirs: &crate::git_refs::GitDirs) -> Option<&'static str> {
    crate::git_refs::origin_has(dirs, orion_core::AUTO_BASE).then_some(orion_core::AUTO_BASE)
}

/// **Base branch** `auto` with the branch it picks for the repo at
/// `repo`: `auto · dev`, or `auto` alone while the repo doesn't say.
pub fn auto_base_label(repo: &Path) -> String {
    let picked = crate::git_refs::dirs(repo).and_then(|dirs| {
        auto_base_in(&dirs)
            .map(str::to_string)
            .or_else(|| crate::git_refs::origin_default(&dirs))
    });
    match picked {
        Some(branch) => format!("{AUTO_CHOICE} · {branch}"),
        None => AUTO_CHOICE.into(),
    }
}

/// Whether `kind`'s CLI resolves on this process's PATH right now. A fast
/// synchronous check for picker filtering only; the daemon re-probes
/// through the login shell at launch, which can see shims PATH misses.
/// Whether `program` resolves on this process's PATH right now — the
/// fast check behind [`Config::offered_harnesses`], for built-ins and
/// customs alike.
pub fn program_installed(program: &str) -> bool {
    program_on(&search_path(), program)
}

/// The PATH programs are looked up on: this process's — or, in a test
/// that named one ([`with_search_path`]), that test's, so no test swaps
/// the process-wide PATH under every other test's `git`.
pub fn search_path() -> std::ffi::OsString {
    #[cfg(test)]
    if let Some(path) = SEARCH_PATH.with(|p| p.borrow().clone()) {
        return path;
    }
    std::env::var_os("PATH").unwrap_or_default()
}

#[cfg(test)]
thread_local! {
    static SEARCH_PATH: std::cell::RefCell<Option<std::ffi::OsString>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with [`search_path`] — and so [`program_installed`] — reading
/// `path` on this test's thread.
#[cfg(test)]
pub fn with_search_path<T>(path: std::ffi::OsString, f: impl FnOnce() -> T) -> T {
    SEARCH_PATH.with(|slot| {
        let prev = slot.replace(Some(path));
        let out = f();
        slot.replace(prev);
        out
    })
}

/// Whether `program` is a file in one of the directories `paths` lists,
/// PATH-style.
fn program_on(paths: &std::ffi::OsStr, program: &str) -> bool {
    crate::install::which(paths, program).is_some()
}

/// [`DEFAULT_CHOICE`] (or blank) → None; anything else passes through.
pub(crate) fn non_default(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && !value.eq_ignore_ascii_case(DEFAULT_CHOICE)).then(|| value.to_string())
}

pub(crate) fn on_off(v: bool) -> &'static str {
    if v {
        "on"
    } else {
        "off"
    }
}

/// The two settings layers merged, `local` over `path`. What this build
/// can't read is logged and remembered in [`Config::skipped`], so a save
/// leaves it as stored.
fn load_layers(path: &Path, local: &Path) -> Config {
    let loaded = orion_core::settings::load::<Config>(path, local);
    for problem in &loaded.problems {
        tracing::warn!("{problem}");
    }
    if !loaded.skipped.is_empty() {
        tracing::warn!(keys = ?loaded.skipped, "settings this build can't read keep their defaults");
    }
    let mut cfg = Config {
        skipped: loaded.skipped,
        ..loaded.value
    };
    cfg.migrate();
    cfg
}

impl Config {
    /// What an older release stored, in the words this one keeps, so the
    /// next save writes it once: the retired `pr_autofix` — `off`, or on
    /// in any other word — is the PR fixer's on/off, unless the PR fixer
    /// already says.
    fn migrate(&mut self) {
        use crate::automations::Automation;
        if let Some(old) = &self.pr_autofix {
            let on = !old.trim().eq_ignore_ascii_case("off");
            let fixer = self.automations.of_mut(Automation::PrFixer);
            fixer.on.get_or_insert(on);
        }
        self.move_harness_keys();
        // An entry left with nothing to say goes, as `set_project` has it.
        self.projects.retain(|_, settings| {
            let held = settings.other.len();
            settings
                .other
                .retain(|key, _| !DEAD_PROJECT_KEYS.contains(&key.as_str()));
            settings.other.len() == held || *settings != ProjectSettings::default()
        });
    }

    /// ONE STORE PER HARNESS: carry what an older release kept elsewhere
    /// for a harness's model, effort and name into its `harnesses.<id>`
    /// entry, where the map does not already say. The built-ins' flat
    /// `claude_model`, `claude_effort`, `codex_model`, … keys; a Claude
    /// account's copy of the default account's model and effort, which an
    /// older release let it follow until it had its own — each gets its
    /// own now, so it launches as it did; and a `claude_accounts` entry's
    /// `name`, which becomes its label. The flat keys are spent and the
    /// save after drops them; the name is never written again. Nothing
    /// moves while `harnesses` is a map this build can't read, which a
    /// save would write over.
    fn move_harness_keys(&mut self) {
        if self.skipped.contains("harnesses") {
            return;
        }
        let flat = [
            (
                "claude",
                self.claude_model.take(),
                self.claude_effort.take(),
            ),
            ("codex", self.codex_model.take(), self.codex_effort.take()),
            (
                "cursor",
                self.cursor_model.take(),
                self.cursor_effort.take(),
            ),
            ("opencode", self.opencode_model.take(), None),
        ];
        // Every older release wrote the flat keys: a file holding one is
        // a file from before an account had defaults of its own.
        let older = flat.iter().any(|(_, m, e)| m.is_some() || e.is_some());
        for (id, model, effort) in flat {
            self.adopt_defaults(id, model.as_deref(), effort.as_deref());
        }
        let accounts = orion_core::harness::account_ids(&self.claude_accounts);
        if older {
            let claude = self.harnesses.get(AgentKind::Claude.as_str());
            let (model, effort) = (
                claude.and_then(|o| o.model_default.clone()),
                claude.and_then(|o| o.effort_default.clone()),
            );
            for id in &accounts {
                self.adopt_defaults(id, model.as_deref(), effort.as_deref());
            }
        }
        for account in &mut self.claude_accounts {
            let id = account.id.trim();
            let name = std::mem::take(&mut account.name);
            let name = name.trim();
            if accounts.iter().any(|known| known == id) && !name.is_empty() {
                let over = self.harnesses.entry(id.to_string()).or_default();
                over.label.get_or_insert_with(|| name.to_string());
            }
        }
    }

    /// `model` and `effort` as `id`'s own defaults, each where its
    /// `harnesses` entry names none and the value is more than the
    /// `default` sentinel. No entry is made for nothing.
    fn adopt_defaults(&mut self, id: &str, model: Option<&str>, effort: Option<&str>) {
        let (model, effort) = (model.and_then(non_default), effort.and_then(non_default));
        let over = self.harnesses.get(id);
        let model = model.filter(|_| over.and_then(|o| o.model_default.as_ref()).is_none());
        let effort = effort.filter(|_| over.and_then(|o| o.effort_default.as_ref()).is_none());
        if model.is_none() && effort.is_none() {
            return;
        }
        let over = self.harness_override_mut(id);
        if let Some(model) = model {
            over.model_default = Some(model);
        }
        if let Some(effort) = effort {
            over.effort_default = Some(effort);
        }
    }
}

/// Test shorthand: the settings at `path`, local layer beside it.
#[cfg(test)]
fn load_from(path: &Path) -> Config {
    load_layers(path, &sibling_local_path(path))
}

/// The object a settings file holds, to patch keys into: empty when the
/// file is missing or isn't a JSON object (the save replaces it, as it
/// always has), an error only when the file is there and can't be read.
fn patchable_object(path: &Path) -> std::io::Result<orion_core::settings::Object> {
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(match serde_json::from_str(&raw) {
            Ok(serde_json::Value::Object(obj)) => obj,
            _ => orion_core::settings::Object::new(),
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(err) => Err(err),
    }
}

fn invalid_data(err: serde_json::Error) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, err)
}

fn settings_path() -> PathBuf {
    #[cfg(test)]
    {
        if let Some(path) = CONFIG_PATH_OVERRIDE.with(|p| p.borrow().clone()) {
            return path;
        }
    }
    orion_core::paths::config_path()
}

/// The local layer. A test's path override moves it too, beside the
/// overriding file, so no test reads the dev's own.
fn local_settings_path() -> PathBuf {
    #[cfg(test)]
    {
        if let Some(path) = CONFIG_PATH_OVERRIDE.with(|p| p.borrow().clone()) {
            return sibling_local_path(&path);
        }
    }
    orion_core::paths::config_local_path()
}

#[cfg(test)]
thread_local! {
    static CONFIG_PATH_OVERRIDE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static SHIPPED_DEFAULTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with the defaults a release ships — Grok Build off — where a
/// test otherwise keeps every harness on.
#[cfg(test)]
pub fn with_shipped_defaults<T>(f: impl FnOnce() -> T) -> T {
    SHIPPED_DEFAULTS.with(|cell| {
        let prev = cell.replace(true);
        let out = f();
        cell.set(prev);
        out
    })
}

/// Whether this test thread pinned the config to a file of its own —
/// what a read of anything the config names (an account's sign-in) needs
/// first, so no test reads the developer's.
#[cfg(test)]
pub fn config_pinned() -> bool {
    CONFIG_PATH_OVERRIDE.with(|p| p.borrow().is_some())
}

#[cfg(test)]
pub fn with_config_path<T>(path: PathBuf, f: impl FnOnce() -> T) -> T {
    CONFIG_PATH_OVERRIDE.with(|slot| {
        let prev = slot.replace(Some(path));
        let out = f();
        slot.replace(prev);
        out
    })
}

/// Test-only accessors: nothing in the app reads these any more.
#[cfg(test)]
impl Config {
    /// Harness `id`'s default model or effort, through the write path the
    /// settings take.
    pub fn set_default(&mut self, id: &str, field: HarnessField, value: &str) {
        match field {
            HarnessField::Model => self.set_harness_model(id, value.into()),
            HarnessField::Effort => self.set_harness_effort(id, value.into()),
            HarnessField::Enabled => panic!("a default is a model or an effort"),
        }
    }

    /// What `harnesses.<id>` holds for a default model or effort —
    /// `default` while nothing has been written.
    pub fn stored(&self, id: &str, field: HarnessField) -> String {
        let over = self.harnesses.get(id);
        let value = match field {
            HarnessField::Model => over.and_then(|o| o.model_default.clone()),
            HarnessField::Effort => over.and_then(|o| o.effort_default.clone()),
            HarnessField::Enabled => panic!("a default is a model or an effort"),
        };
        value.unwrap_or_else(|| DEFAULT_CHOICE.into())
    }

    /// [`Config::save`] into `path`, with its local layer beside it.
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        self.write_layers(path, &sibling_local_path(path), false)
    }
}

#[cfg(test)]
/// `config.local.json` beside `path`: the local layer of a settings file
/// that is not this orion's own — a test's, or [`Config::save_to`]'s.
fn sibling_local_path(path: &Path) -> PathBuf {
    path.with_file_name("config.local.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_from_civil_counts_from_the_epoch() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(
            days_from_civil(2026, 9, 24) - days_from_civil(2026, 8, 22),
            33
        );
    }
    use crate::keymap::Keymap;

    /// The retired `pr_autofix` loads as nothing a setting reads and
    /// survives a save as written; its value seeds the PR fixer's on/off
    /// once — `off` off, any other word on — and the PR fixer's own entry
    /// wins after that.
    #[test]
    fn the_retired_pr_autofix_seeds_the_pr_fixer_once() {
        use crate::automations::Automation;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for (word, on) in [
            ("off", false),
            (" Off ", false),
            ("auto", true),
            ("ask", true),
        ] {
            std::fs::write(&path, format!(r#"{{"pr_autofix": "{word}"}}"#)).unwrap();
            let cfg = load_from(&path);
            assert_eq!(cfg.automations.is_on(Automation::PrFixer), on, "{word}");
            cfg.save_to(&path).unwrap();
            let saved = read_json_file(&path);
            assert_eq!(saved["pr_autofix"], word, "survives a save");
            assert_eq!(saved["automations"]["per"]["pr_fixer"]["on"], on);
        }
        // Seeded once: the PR fixer's own word stands from then on.
        std::fs::write(
            &path,
            r#"{"pr_autofix": "off", "automations": {"per": {"pr_fixer": {"on": true}}}}"#,
        )
        .unwrap();
        assert!(load_from(&path).automations.is_on(Automation::PrFixer));
        // A config with neither has it on.
        let none: Config = serde_json::from_str("{}").unwrap();
        assert!(none.automations.is_on(Automation::PrFixer));
        assert_eq!(none.automations.max_running, 3);
    }

    /// The `automations` keys round-trip through a save.
    #[test]
    fn automations_settings_round_trip() {
        use crate::automations::config::{Schedule, Whose};
        use crate::automations::Automation;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut cfg = Config::default();
        cfg.automations.max_running = 3;
        let bug = cfg.automations.of_mut(Automation::BugFixer);
        bug.on = Some(true);
        bug.extra_steer = "Keep it small.".into();
        bug.labels = vec!["Bug".into(), "Regression".into()];
        bug.preset = Some("Careful".into());
        let review = cfg.automations.of_mut(Automation::WeekReview);
        review.when = Some(Schedule {
            day: "fri".into(),
            at: "08:30".into(),
        });
        review.whose = Whose::WholeTeam;
        cfg.save_to(&path).unwrap();
        let loaded = load_from(&path);
        assert!(loaded.skipped.is_empty(), "{:?}", loaded.skipped);
        assert_eq!(loaded.automations, cfg.automations);
    }

    /// The config file the newest release wrote, every key off its
    /// default; see [`the_newest_releases_config_still_loads_every_key`].
    /// Replace it when a release changes the keys it writes.
    const NEWEST_RELEASE_CONFIG: &str = include_str!("../../orion-core/fixtures/config-2.2.1.json");

    fn read_json_file(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// Run `f` with the config pinned to an empty temp file, so every
    /// registry read (Accounts rows, choice lists, tab lengths) sees a
    /// fresh install — never the dev's own file.
    fn with_empty_config<T>(f: impl FnOnce() -> T) -> T {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{}").unwrap();
        with_config_path(path, f)
    }

    fn words(choices: Vec<Choice>) -> Vec<String> {
        choices.into_iter().map(|c| c.word).collect()
    }

    fn labels(choices: Vec<Choice>) -> Vec<String> {
        choices.into_iter().map(|c| c.label).collect()
    }

    /// `base_fetch` reads as a span, `off` as never, and a typo as the
    /// default rather than as off.
    #[test]
    fn base_fetch_reads_as_a_span() {
        let with = |v: &str| Config {
            base_fetch: v.into(),
            ..Config::default()
        };
        let mins = |n: u64| Some(Duration::from_secs(n * 60));
        assert_eq!(Config::default().base_fetch_after(), mins(30));
        assert_eq!(with("15m").base_fetch_after(), mins(15));
        assert_eq!(with("2h").base_fetch_after(), mins(120));
        assert_eq!(with("off").base_fetch_after(), None);
        assert_eq!(with("soon").base_fetch_after(), mins(30));
    }

    /// The compatibility rule in docs/configuration.md, against the file
    /// the newest release wrote: a key this build still has loads to
    /// exactly the value that release wrote — a type change would leave it
    /// unreadable, or read back as something else here — and a key this
    /// build has retired loads as nothing. A save writes every one of them
    /// back as it was, the retired ones untouched — all but a built-in's
    /// flat model and effort, which move into its `harnesses` entry.
    #[test]
    fn the_newest_releases_config_still_loads_every_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, NEWEST_RELEASE_CONFIG).unwrap();
        let loaded = load_from(&path);
        assert!(
            loaded.skipped.is_empty(),
            "keys this build can't read: {:?}",
            loaded.skipped
        );
        let known = serde_json::to_value(&loaded).unwrap();
        let fixture: serde_json::Value = serde_json::from_str(NEWEST_RELEASE_CONFIG).unwrap();
        let fixture = fixture.as_object().unwrap();
        // A moved key is never written, so it is checked where it waits
        // for its migration instead.
        let moved = [
            ("worktree_base_branch", &loaded.worktree_base_branch),
            ("worktree_containers", &loaded.worktree_containers),
            ("pr_merge_method", &loaded.pr_merge_method),
            ("autofix_model", &loaded.autofix_model),
            ("autofix_effort", &loaded.autofix_effort),
            ("review_account", &loaded.review_account),
            ("review_model", &loaded.review_model),
            ("review_effort", &loaded.review_effort),
        ];
        // A built-in's flat model or effort moves into its `harnesses`
        // entry as the file loads: checked there, and the map checked
        // for holding all it was written with besides.
        let into_harnesses = [
            ("claude_model", "claude", HarnessField::Model),
            ("claude_effort", "claude", HarnessField::Effort),
            ("codex_model", "codex", HarnessField::Model),
            ("codex_effort", "codex", HarnessField::Effort),
            ("cursor_model", "cursor", HarnessField::Model),
            ("cursor_effort", "cursor", HarnessField::Effort),
            ("opencode_model", "opencode", HarnessField::Model),
        ];
        assert_eq!(
            moved.len() + into_harnesses.len(),
            loaded.moved_keys().len(),
            "every moved key"
        );
        let holds_as_written = |map: &serde_json::Value, written: &serde_json::Value| {
            for (id, entry) in written.as_object().unwrap() {
                for (field, value) in entry.as_object().unwrap() {
                    assert_eq!(&map[id][field], value, "harnesses.{id}.{field}");
                }
            }
        };
        // `projects` without the keys nothing reads any more, and without
        // an entry that held only those.
        let living = |projects: &serde_json::Value| {
            let mut projects = projects.clone();
            projects.as_object_mut().unwrap().retain(|_, entry| {
                let entry = entry.as_object_mut().unwrap();
                entry.retain(|key, _| !DEAD_PROJECT_KEYS.contains(&key.as_str()));
                !entry.is_empty()
            });
            projects
        };
        let mut retired = 0;
        for (key, value) in fixture {
            if let Some((_, held)) = moved.iter().find(|(name, _)| name == key) {
                assert_eq!(held.as_deref(), value.as_str(), "`{key}` waits as written");
                continue;
            }
            if let Some((_, id, field)) = into_harnesses.iter().find(|(name, ..)| name == key) {
                assert_eq!(
                    loaded.stored(id, *field),
                    value.as_str().unwrap(),
                    "`{key}`"
                );
                continue;
            }
            match known.get(key) {
                Some(map) if key == "harnesses" => holds_as_written(map, value),
                Some(loaded) if key == "projects" => assert_eq!(*loaded, living(value)),
                Some(loaded) => assert_eq!(loaded, value, "`{key}` no longer loads as written"),
                None => retired += 1,
            }
        }
        assert!(retired > 0, "the release wrote keys this build has retired");
        loaded.save_to(&path).unwrap();
        let saved = read_json_file(&path);
        for (key, value) in fixture {
            if into_harnesses.iter().any(|(name, ..)| name == key) {
                assert!(saved.get(key).is_none(), "`{key}` is spent after a save");
            } else if key == "harnesses" {
                holds_as_written(&saved[key], value);
            } else if key == "projects" {
                assert_eq!(saved[key], living(value));
            } else {
                assert_eq!(saved.get(key), Some(value), "`{key}` after a save");
            }
        }
    }

    /// A retired key — one an older orion wrote that this build no longer
    /// has, at the top level or inside a project's entry — loads as
    /// nothing and costs nothing, and a save writes it back where it was
    /// for the older builds that still read it. An entry that only carries
    /// such a key is kept for it, not dropped as all-default.
    #[test]
    fn a_retired_key_loads_as_nothing_and_survives_a_save() {
        let other = Path::new("/tmp/other");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
              "confirm_on_archive": true,
              "show_all_worktrees": false,
              "projects": {
                "/tmp/other": { "hide_root_worktree": true, "future_row": "x" }
              }
            }"#,
        )
        .unwrap();
        let mut cfg = load_from(&path);
        assert!(cfg.skipped.is_empty(), "{:?}", cfg.skipped);
        assert_eq!(
            cfg.project(other).other.get("hide_root_worktree"),
            Some(&serde_json::json!(true)),
            "an entry's key rides along unread"
        );

        cfg.spotify = false;
        let kept = cfg.project(other);
        cfg.set_project(other, kept);
        cfg.save_to(&path).unwrap();
        let saved = read_json_file(&path);
        assert_eq!(saved["confirm_on_archive"], true);
        assert_eq!(saved["show_all_worktrees"], false);
        assert_eq!(
            saved["projects"],
            serde_json::json!({
                "/tmp/other": { "hide_root_worktree": true, "future_row": "x" }
            })
        );
    }

    /// A value this build can't read — a newer orion's, most likely — costs
    /// only its own key, and a save leaves it as stored until the setting is
    /// changed here.
    #[test]
    fn an_unreadable_key_keeps_the_rest_and_outlives_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"theme": "ocean", "spotify": "auto", "animations": false}"#,
        )
        .unwrap();
        let mut cfg = load_from(&path);
        assert_eq!(cfg.theme, "ocean");
        assert!(!cfg.animations);
        assert!(cfg.spotify);
        assert_eq!(cfg.skipped, BTreeSet::from(["spotify".to_string()]));

        cfg.done_sound = "Ping".into();
        cfg.save_to(&path).unwrap();
        let saved = read_json_file(&path);
        assert_eq!(saved["spotify"], "auto", "left as stored");
        assert_eq!(saved["done_sound"], "Ping");
        assert_eq!(saved["theme"], "ocean");

        cfg.toggle(SettingKind::Spotify);
        cfg.save_to(&path).unwrap();
        assert_eq!(
            read_json_file(&path)["spotify"],
            false,
            "changing it here is a real edit"
        );
    }

    /// `config.local.json` wins key by key, and a key it holds is saved back
    /// into it — never copied into the portable `config.json`.
    #[test]
    fn the_local_layer_overrides_and_keeps_its_own_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let local = dir.path().join("config.local.json");
        std::fs::write(&path, r#"{"done_sound": "Ping", "theme": "ocean"}"#).unwrap();
        std::fs::write(&local, r#"{"done_sound": "Pop"}"#).unwrap();
        let mut cfg = load_from(&path);
        assert_eq!(cfg.done_sound, "Pop");
        assert_eq!(cfg.theme, "ocean");

        cfg.theme = "forest".into();
        cfg.save_to(&path).unwrap();
        assert_eq!(read_json_file(&path)["theme"], "forest");
        assert_eq!(
            read_json_file(&path)["done_sound"],
            "Ping",
            "the local value stays local"
        );
        assert_eq!(
            read_json_file(&local),
            serde_json::json!({"done_sound": "Pop"})
        );

        cfg.done_sound = "Hero".into();
        cfg.save_to(&path).unwrap();
        assert_eq!(read_json_file(&local)["done_sound"], "Hero");
        assert_eq!(read_json_file(&path)["done_sound"], "Ping");
    }

    #[test]
    fn reset_removes_the_local_layer_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let local = dir.path().join("config.local.json");
        with_config_path(path.clone(), || {
            std::fs::write(&local, r#"{"theme": "rose"}"#).unwrap();
            assert_eq!(Config::load().theme, "rose");
            Config::reset_to_defaults().unwrap();
            assert!(!local.exists());
            assert_eq!(Config::load().theme, Config::default().theme);
        });
    }

    #[test]
    fn reset_rewrites_the_file_from_scratch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        with_config_path(path.clone(), || {
            let mut cfg = Config {
                theme: "midnight".into(),
                animations: false,
                ..Config::default()
            };
            cfg.keybindings.insert("git_diff".into(), "f9".into());
            cfg.save().unwrap();
            // A key the overlay doesn't own survives an ordinary save…
            let mut root: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            root["hand_added_key"] = serde_json::json!(false);
            std::fs::write(&path, serde_json::to_vec_pretty(&root).unwrap()).unwrap();
            Config::load().save().unwrap();
            let raw = std::fs::read_to_string(&path).unwrap();
            assert!(
                raw.contains("hand_added_key"),
                "save() patches, keeping foreign keys:\n{raw}"
            );

            // …but not a reset: the file starts over from an empty object.
            let reset = Config::reset_to_defaults().unwrap();
            assert!(reset.animations);
            assert!(reset.keybindings.is_empty());
            let raw = std::fs::read_to_string(&path).unwrap();
            assert!(
                !raw.contains("hand_added_key"),
                "foreign key survived:\n{raw}"
            );
            let loaded = Config::load();
            assert_eq!(loaded.theme, Config::default().theme);
            assert!(loaded.animations);
            assert!(loaded.keybindings.is_empty());
        });
    }

    /// A project's **Base branch** is a typed row of its own on the
    /// project's page, `auto` until typed, kept in that project's entry and
    /// nowhere else.
    #[test]
    fn base_branch_is_a_typed_project_row_that_defaults_to_auto() {
        let demo = Path::new("/tmp/demo");
        let other = Path::new("/tmp/other");
        let mut cfg = Config::default();
        assert_eq!(
            cfg.project(demo).value_label(SettingKind::BaseBranch),
            AUTO_CHOICE
        );
        assert!(SettingKind::BaseBranch.is_text() && SettingKind::BaseBranch.is_project());
        assert_eq!(
            spec_for(SettingKind::BaseBranch).map(|s| s.label),
            Some("Base branch")
        );

        assert!(cfg.set_project_text(demo, SettingKind::BaseBranch, "  dev "));
        assert_eq!(cfg.project(demo).base_branch, "dev", "trimmed");
        assert_eq!(cfg.project_text_value(demo, SettingKind::BaseBranch), "dev");
        assert_eq!(cfg.project(other).base_branch, "", "another project's own");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        let saved = read_json_file(&path);
        assert_eq!(saved["projects"]["/tmp/demo"]["base_branch"], "dev");
        assert!(saved.get("worktree_base_branch").is_none());
        assert_eq!(load_from(&path).project(demo).base_branch, "dev");

        // Empty is the way back to auto, and leaves no entry behind.
        assert!(cfg.set_project_text(demo, SettingKind::BaseBranch, "   "));
        cfg.save_to(&path).unwrap();
        assert_eq!(read_json_file(&path)["projects"], serde_json::json!({}));
    }

    /// The global `worktree_base_branch` and `worktree_containers` an
    /// older release kept move into every project once the tree is known —
    /// a project's own value wins — and the save after drops both keys.
    /// Until then a save leaves them in the file for the move to read.
    #[test]
    fn the_old_global_base_branch_and_containers_move_into_every_project() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
              "worktree_base_branch": "dev",
              "worktree_containers": "remove+volumes",
              "projects": {
                "/src/riplo-os": { "setup_command": "just setup" },
                "/src/pinned": { "base_branch": "main", "worktree_containers": "stop" }
              }
            }"#,
        )
        .unwrap();
        let mut cfg = load_from(&path);
        assert!(cfg.skipped.is_empty(), "{:?}", cfg.skipped);

        // A save before the tree is known keeps both for later.
        cfg.theme = "ocean".into();
        cfg.save_to(&path).unwrap();
        let saved = read_json_file(&path);
        assert_eq!(saved["worktree_base_branch"], "dev");
        assert_eq!(saved["worktree_containers"], "remove+volumes");

        let mut cfg = load_from(&path);
        let tree = [PathBuf::from("/src/riplo-os"), PathBuf::from("/src/new")];
        assert!(cfg.adopt_project_keys(&tree));
        let riplo = cfg.project(Path::new("/src/riplo-os"));
        assert_eq!(riplo.base_branch, "dev");
        assert_eq!(riplo.containers(), WorktreeContainers::RemoveVolumes);
        assert_eq!(
            riplo.other["setup_command"], "just setup",
            "the rest of the entry kept, a retired key too"
        );
        assert_eq!(cfg.project(Path::new("/src/new")).base_branch, "dev");
        let pinned = cfg.project(Path::new("/src/pinned"));
        assert_eq!(pinned.base_branch, "main", "a project's own value wins");
        assert_eq!(pinned.containers(), WorktreeContainers::Stop);
        assert!(!cfg.adopt_project_keys(&tree), "once");

        cfg.save_to(&path).unwrap();
        let saved = read_json_file(&path);
        assert!(saved.get("worktree_base_branch").is_none(), "{saved}");
        assert!(saved.get("worktree_containers").is_none(), "{saved}");
        assert_eq!(saved["projects"]["/src/new"]["base_branch"], "dev");
        assert_eq!(
            saved["projects"]["/src/riplo-os"]["worktree_containers"],
            "remove+volumes"
        );
        let mut again = load_from(&path);
        assert!(!again.adopt_project_keys(&tree), "nothing left to move");
        assert_eq!(again.project(Path::new("/src/new")).base_branch, "dev");
    }

    /// The old keys wait for a tree that names a project — an empty
    /// snapshot spends nothing, even with `projects` naming some — and for
    /// a `projects` map this build can read.
    #[test]
    fn the_old_global_keys_wait_for_a_project() {
        let mut cfg: Config = serde_json::from_str(
            r#"{"worktree_base_branch": "dev", "projects": {"/src/old": {"run_command": "x"}}}"#,
        )
        .unwrap();
        assert!(!cfg.adopt_project_keys(&[]));
        assert_eq!(cfg.worktree_base_branch.as_deref(), Some("dev"));
        assert!(cfg.adopt_project_keys(&[PathBuf::from("/src/app")]));
        assert_eq!(cfg.project(Path::new("/src/app")).base_branch, "dev");
        assert_eq!(cfg.project(Path::new("/src/old")).base_branch, "dev");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"worktree_base_branch": "dev", "projects": {"/src/app": {"base_branch": 7}}}"#,
        )
        .unwrap();
        let mut cfg = load_from(&path);
        assert!(cfg.skipped.contains("projects"));
        assert!(!cfg.adopt_project_keys(&[PathBuf::from("/src/app")]));
    }

    /// The old global **Merge method** becomes every project's memory of
    /// its last merge, so the merge form opens where it did; a project
    /// that already merged its own way keeps that. After, each merge
    /// writes its own project's method — squash, the default, as nothing.
    #[test]
    fn the_old_merge_method_moves_into_every_project_and_merges_remember_theirs() {
        use crate::pr_actions::MergeMethod;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
              "pr_merge_method": "rebase",
              "projects": { "/src/own": { "merge_method": "merge" } }
            }"#,
        )
        .unwrap();
        let mut cfg = load_from(&path);
        let (app, own) = (Path::new("/src/app"), Path::new("/src/own"));
        assert!(cfg.adopt_project_keys(&[app.to_path_buf()]));
        assert_eq!(cfg.merge_method(app), MergeMethod::Rebase);
        assert_eq!(cfg.merge_method(own), MergeMethod::Merge, "its own wins");
        cfg.save_to(&path).unwrap();
        let saved = read_json_file(&path);
        assert!(saved.get("pr_merge_method").is_none(), "{saved}");
        assert_eq!(saved["projects"]["/src/app"]["merge_method"], "rebase");

        // A merge by squash is the default again: nothing to keep.
        cfg.remember_merge_method(app, MergeMethod::Squash);
        assert_eq!(cfg.merge_method(app), MergeMethod::Squash);
        cfg.save_to(&path).unwrap();
        assert!(read_json_file(&path)["projects"].get("/src/app").is_none());

        // A squash global moves nothing: squash is where a project starts.
        let mut squash: Config = serde_json::from_str(r#"{"pr_merge_method": "squash"}"#).unwrap();
        assert!(squash.adopt_project_keys(&[app.to_path_buf()]));
        assert!(squash.projects.is_empty(), "{:?}", squash.projects);
    }

    #[test]
    fn done_sound_defaults_to_glass_persists_and_resolves() {
        let mut cfg = Config::default();
        assert_eq!(cfg.done_sound, "Glass");
        // A config predating the key dings too.
        let old: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(old.done_sound, "Glass");

        assert_eq!(words(cfg.choices(SettingKind::DoneSound)), SOUNDS);
        cfg.choose(SettingKind::DoneSound, "bell");
        assert_eq!(cfg.chosen(SettingKind::DoneSound), "bell");
        cfg.choose(SettingKind::DoneSound, "Glass");
        assert_eq!(cfg.value_label(SettingKind::DoneSound), "Glass");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert_eq!(load_from(&path).done_sound, "Glass");

        // Silence, the bell, and every reason a name falls back to it.
        assert_eq!(resolve_sound("off", false), None);
        assert_eq!(resolve_sound("OFF", false), None);
        assert_eq!(resolve_sound("", false), None);
        assert_eq!(resolve_sound("bell", false), Some(Sound::Bell));
        assert_eq!(
            resolve_sound("Glass", true),
            Some(Sound::Bell),
            "over ssh afplay would ring the remote box"
        );
        assert_eq!(resolve_sound("NoSuchSound", false), Some(Sound::Bell));
        assert_eq!(resolve_sound("../etc/passwd", false), Some(Sound::Bell));
        assert_eq!(
            resolve_sound("Glass", false),
            Some(Sound::File(Path::new(MACOS_SOUNDS_DIR).join("Glass.aiff")))
        );
    }

    #[test]
    fn feedback_sound_defaults_to_sosumi_persists_and_resolves() {
        let mut cfg = Config::default();
        assert_eq!(cfg.feedback_sound, "Sosumi");
        assert_ne!(
            cfg.feedback_sound, cfg.done_sound,
            "red and green must sound different"
        );
        // A config predating the key rings too.
        let old: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(old.feedback_sound, "Sosumi");
        // …and one that only ever set the done sound keeps it.
        let old: Config = serde_json::from_str(r#"{"done_sound": "Ping"}"#).unwrap();
        assert_eq!(old.done_sound, "Ping");
        assert_eq!(old.feedback_sound, "Sosumi");

        cfg.choose(SettingKind::FeedbackSound, "Basso");
        assert_eq!(cfg.value_label(SettingKind::FeedbackSound), "Basso");
        assert_eq!(cfg.done_sound, "Glass", "the done sound is its own row");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.feedback_sound = "off".into();
        cfg.save_to(&path).unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.feedback_sound, "off");
        assert_eq!(loaded.feedback_sound(), None, "off is silence for both");
        assert_eq!(loaded.done_sound, "Glass");

        // The same resolution as the done sound: the bell over ssh,
        // silence for off.
        assert_eq!(resolve_sound("Sosumi", true), Some(Sound::Bell));
        assert_eq!(
            resolve_sound("Sosumi", false),
            Some(Sound::File(Path::new(MACOS_SOUNDS_DIR).join("Sosumi.aiff")))
        );
    }

    /// Every row that is a switch flips, and flips back; every row picked
    /// from a list takes each thing on it, and says that is what it is.
    #[test]
    fn every_switch_flips_and_every_list_takes_what_it_offers() {
        with_empty_config(|| {
            let mut cfg = Config::default();
            let own = all_settings().filter(|spec| !spec.kind.is_project());
            for kind in own.map(|spec| spec.kind) {
                let was = cfg.value_label(kind);
                if kind.is_toggle() {
                    cfg.toggle(kind);
                    assert_ne!(cfg.value_label(kind), was, "{kind:?}");
                    cfg.toggle(kind);
                    assert_eq!(cfg.value_label(kind), was, "{kind:?}");
                }
                assert!(
                    kind.is_toggle()
                        || kind.is_text()
                        || !cfg.choices(kind).is_empty()
                        || matches!(
                            kind,
                            SettingKind::Connection(_) | SettingKind::Away(AwayField::ByHand)
                        ),
                    "{kind:?} can't be changed"
                );
                for choice in cfg.choices(kind) {
                    cfg.choose(kind, &choice.word);
                    assert_eq!(cfg.chosen(kind), choice.word, "{kind:?}");
                }
            }
        });
    }

    /// A `config.json` without a `harnesses` key — `{}`, or a file from
    /// before orion first rewrote it — starts Grok Build off, as a fresh
    /// config does. A map that is there is read as written: grok on when
    /// it says so, and an empty one leaves the compiled-in default (on).
    #[test]
    fn a_config_without_harnesses_starts_grok_off() {
        with_shipped_defaults(|| {
            let grok = |cfg: &Config| {
                cfg.raw_harness_registry()
                    .into_iter()
                    .find(|entry| entry.id == "grok")
                    .expect("grok is built in")
                    .enabled
            };
            assert!(!grok(&Config::default()));
            let missing: Config = serde_json::from_str("{}").unwrap();
            assert!(!grok(&missing), "no key reads as a fresh config");
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            std::fs::write(&path, r#"{"claude_enabled": true, "theme": "ocean"}"#).unwrap();
            assert!(!grok(&load_from(&path)), "nor through the layered load");

            let on: Config =
                serde_json::from_str(r#"{"harnesses": {"grok": {"enabled": true}}}"#).unwrap();
            assert!(grok(&on), "an explicit switch stands");
            let empty: Config = serde_json::from_str(r#"{"harnesses": {}}"#).unwrap();
            assert!(empty.harnesses.is_empty(), "an explicit map, as written");
            assert!(grok(&empty));
        });
        let test: Config = serde_json::from_str("{}").unwrap();
        assert!(test.harnesses.is_empty(), "tests keep the compiled-in set");
    }

    #[test]
    fn outside_editor_defaults_to_auto_and_persists() {
        let mut cfg = Config::default();
        assert_eq!(cfg.outside_editor, "auto");
        assert_eq!(
            words(cfg.choices(SettingKind::OutsideEditor)),
            crate::outside_editor::CHOICES
        );
        cfg.outside_editor = "VSCode".into();
        assert_eq!(
            cfg.chosen(SettingKind::OutsideEditor),
            "vscode",
            "a hand-typed case is still its choice"
        );
        cfg.choose(SettingKind::OutsideEditor, "sublime");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert_eq!(load_from(&path).outside_editor, "sublime");
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.outside_editor, "auto", "a config predating the key");
    }

    #[test]
    fn theme_picks_a_preset_and_resolves() {
        let mut cfg = Config::default();
        assert_eq!(cfg.theme, "default");
        assert_eq!(cfg.theme(), crate::theme::Theme::default());
        cfg.choose(SettingKind::Theme, "ocean");
        assert_ne!(cfg.theme(), crate::theme::Theme::default());
        // Unknown names (hand-edited config)
        // resolve to the default palette rather than erroring.
        cfg.theme = "sparkle".into();
        assert_eq!(cfg.theme(), crate::theme::Theme::default());
    }

    #[test]
    fn animations_default_on_toggle_and_persist() {
        let mut cfg = Config::default();
        assert!(cfg.animations);
        cfg.toggle(SettingKind::Animations);
        assert!(!cfg.animations);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert!(!load_from(&path).animations);
        // A config predating the key keeps animations on.
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(cfg.animations);
    }

    /// With no session to copy, the autofix agent runs on the default
    /// agent at the PR autofix preset's model — one that harness no longer
    /// offers falls back to its own default.
    #[test]
    fn autofix_falls_back_to_the_presets_model() {
        let mut cfg = Config::default();

        let preset = crate::agent_presets::SystemPreset::PrAutofix.default_preset();
        let defaults = cfg.autofix_launch(&preset);
        let gone = AgentPreset {
            model: Some("no-such-model".into()),
            ..preset.clone()
        };
        assert_eq!(cfg.autofix_launch(&gone), defaults);
        let descriptor = cfg.effective_harness(AgentKind::Claude, None);
        if let Some(model) = model_choices_in(&descriptor).get(1) {
            let picked = AgentPreset {
                model: Some(model.clone()),
                ..preset.clone()
            };
            assert_eq!(cfg.autofix_launch(&picked).2.as_ref(), Some(model));
        }

        // A harness pinned on the preset is what it runs on, while it is
        // on; switched off, the default agent stands in.
        let pinned = AgentPreset {
            kind: AgentKind::Codex,
            follow_box: Some(false),
            ..preset
        };
        assert!(cfg.autofix_pins(&pinned));
        assert_eq!(cfg.autofix_launch(&pinned).0, AgentKind::Codex);
        cfg.set_harness_enabled("codex", false);
        assert!(!cfg.autofix_pins(&pinned));
        assert_eq!(cfg.autofix_launch(&pinned).0, defaults.0);
    }

    /// The autofix and week review settings an older release kept in the
    /// file move onto their system presets once, and the save after drops
    /// the old keys. Empty values mean what they meant: the default
    /// agent's own model, sonnet · medium for the review, and for its
    /// account the default agent's — which the preset, following the box,
    /// goes on reading; an account the key named is pinned.
    #[test]
    fn the_old_autofix_and_review_keys_move_onto_the_system_presets() {
        use crate::agent_presets::{ensure_system, SystemPreset};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let work = dir.path().join("work");
        std::fs::write(
            &path,
            format!(
                r#"{{"autofix_model": "", "autofix_effort": "high",
                    "review_account": "", "review_model": "", "review_effort": "low",
                    "quick_prompt_kind": "claude-work",
                    "claude_accounts": [{{"id": "claude-work", "config_dir": "{}"}}]}}"#,
                work.display()
            ),
        )
        .unwrap();
        let mut cfg = load_from(&path);
        assert!(cfg.skipped.is_empty(), "{:?}", cfg.skipped);
        let mut presets = vec![AgentPreset {
            model: Some("opus".into()),
            ..SystemPreset::PrAutofix.default_preset()
        }];
        ensure_system(&mut presets);
        assert!(cfg.move_into_presets(&mut presets));
        let of = |which| presets.iter().find(|p| p.system == Some(which)).unwrap();
        let autofix = of(SystemPreset::PrAutofix);
        assert_eq!(autofix.model, None, "empty was the default agent's own");
        assert_eq!(autofix.effort.as_deref(), Some("high"));
        let review = of(SystemPreset::WeekReview);
        assert!(review.follows_box(), "empty: the default agent's");
        assert_eq!(
            cfg.review_account("").map(|entry| entry.id).as_deref(),
            Some("claude-work"),
            "written where it was: the default agent's account"
        );
        assert_eq!(review.model.as_deref(), Some("sonnet"));
        assert_eq!(review.effort.as_deref(), Some("low"));
        assert!(!cfg.move_into_presets(&mut presets), "once");

        cfg.save_to(&path).unwrap();
        let saved = read_json_file(&path);
        for key in [
            "autofix_model",
            "autofix_effort",
            "review_account",
            "review_model",
            "review_effort",
        ] {
            assert!(saved.get(key).is_none(), "{key} dropped: {saved}");
        }
        assert_eq!(saved["quick_prompt_kind"], "claude-work");

        // An account the old key named stays where it was written.
        let mut cfg: Config = serde_json::from_str(&format!(
            r#"{{"review_account": "claude-work",
                "claude_accounts": [{{"id": "claude-work", "config_dir": "{}"}}]}}"#,
            work.display()
        ))
        .unwrap();
        let mut presets = Vec::new();
        ensure_system(&mut presets);
        assert!(cfg.move_into_presets(&mut presets));
        let review = presets
            .iter()
            .find(|p| p.system == Some(SystemPreset::WeekReview))
            .unwrap();
        assert!(!review.follows_box());
        assert_eq!(
            (review.kind, review.custom_harness.as_deref()),
            (AgentKind::Claude, Some("claude-work"))
        );
    }

    /// SPOTIFY IN FOOTER: on out of the box, toggled off from its
    /// General row, persisted under `spotify`; a config predating the
    /// key turns it on, and a saved `false` is honoured.
    #[test]
    fn spotify_default_on_toggle_and_persist() {
        let mut cfg = Config::default();
        assert!(cfg.spotify);
        cfg.toggle(SettingKind::Spotify);
        assert!(!cfg.spotify);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert!(!load_from(&path).spotify);
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw.get("spotify"), Some(&serde_json::json!(false)));

        let older: Config = serde_json::from_str("{}").unwrap();
        assert!(older.spotify, "a config predating the key turns it on");
    }

    /// FOLLOW NEW SESSION starts on,
    /// toggles like any bool and persists under its own key; a config
    /// predating the key reads as on.
    #[test]
    fn follow_new_session_is_on_by_default_and_persists() {
        let mut cfg = Config::default();
        assert!(cfg.follow_new_session, "a launch lands on its new card");
        assert_eq!(cfg.value_label(SettingKind::FollowNewSession), "on");

        cfg.toggle(SettingKind::FollowNewSession);
        assert!(!cfg.follow_new_session);
        assert_eq!(cfg.value_label(SettingKind::FollowNewSession), "off");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains(r#""follow_new_session": false"#), "{raw}");
        assert!(!load_from(&path).follow_new_session, "off survives a save");

        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(cfg.follow_new_session, "a missing key reads as on");
    }

    /// The retired **Run command**, **Setup command** and **Open command**
    /// (`⌘⇧S` finds the checkout's apps now, and its start does the
    /// setting up): no row for any. A save drops the two nothing reads and
    /// keeps `setup_command`, which a hand-edited entry still runs.
    #[test]
    fn the_retired_commands_have_no_row_and_the_dead_ones_go() {
        for gone in ["Run command", "Setup command", "Open command"] {
            assert!(PROJECT_SETTINGS.iter().all(|s| s.label != gone), "{gone}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let entry = serde_json::json!({
            "run_command": "just start",
            "setup_command": "just setup-worktree",
            "open_command": "open http://localhost:3000",
        });
        std::fs::write(
            &path,
            serde_json::json!({"projects": {
                "/tmp/demo": entry,
                "/tmp/only-dead": { "run_command": "just start" },
            }})
            .to_string(),
        )
        .unwrap();
        let cfg = load_from(&path);
        cfg.save_to(&path).unwrap();
        assert_eq!(
            read_json_file(&path)["projects"],
            serde_json::json!({"/tmp/demo": { "setup_command": "just setup-worktree" }})
        );
    }

    /// **Base branch** `auto` is origin's `dev` where it has one, else
    /// origin's default (empty, which `commit_list::resolve_base` reads);
    /// a branch that was set wins, there or not. The row says which.
    #[test]
    fn auto_base_is_origins_dev_when_it_has_one() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = crate::git_diff::run_git(repo, args).unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        let mut cfg = Config::default();
        assert_eq!(cfg.base_branch(repo), "");
        assert_eq!(auto_base_label(repo), "auto", "no origin to read");

        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        assert_eq!(cfg.base_branch(repo), "");
        assert_eq!(auto_base_label(repo), "auto · main");

        git(&["update-ref", "refs/remotes/origin/dev", "HEAD"]);
        assert_eq!(cfg.base_branch(repo), "dev");
        assert_eq!(auto_base_label(repo), "auto · dev");
        assert_eq!(
            crate::commit_list::resolve_base(repo, &cfg.base_branch(repo)).as_deref(),
            Some("origin/dev")
        );
        git(&["pack-refs", "--all"]);
        assert_eq!(cfg.base_branch(repo), "dev", "packed too");

        assert!(is_base_branch(repo, "dev"));
        assert!(!is_base_branch(repo, "main") && !is_base_branch(repo, ""));

        cfg.set_project_text(repo, SettingKind::BaseBranch, "main");
        assert_eq!(cfg.base_branch(repo), "main");
        assert_eq!(cfg.base_branch(Path::new("/nowhere")), "");
    }

    /// A project's **On worktree delete** starts `off`, takes each of the
    /// four policies for that project alone, each read out in words, and
    /// saves the word the daemon reads in its entry — `off` as nothing at
    /// all; a hand edit off the list reads as `off`.
    #[test]
    fn on_worktree_delete_is_off_by_default_and_kept_per_project() {
        let demo = Path::new("/tmp/demo");
        let mut cfg = Config::default();
        let kind = SettingKind::WorktreeContainers;
        assert_eq!(cfg.project(demo).value_label(kind), "leave them");
        let choices = cfg.choices(kind);
        assert_eq!(words(choices.clone()), WORKTREE_CONTAINERS);
        for choice in choices {
            cfg.set_containers(demo, &choice.word);
            assert_eq!(cfg.project(demo).value_label(kind), choice.label);
        }
        cfg.set_containers(demo, "off");
        assert!(cfg.projects.is_empty(), "off leaves no entry");
        cfg.set_containers(demo, "remove+volumes");
        assert_eq!(cfg.project(demo).worktree_containers, "remove+volumes");
        assert_eq!(
            cfg.project(Path::new("/tmp/other")).containers(),
            WorktreeContainers::Off
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert_eq!(
            read_json_file(&path)["projects"]["/tmp/demo"]["worktree_containers"],
            "remove+volumes"
        );
        assert_eq!(
            load_from(&path).project(demo).containers(),
            WorktreeContainers::RemoveVolumes
        );

        let cfg: Config =
            serde_json::from_str(r#"{"projects": {"/tmp/demo": {"worktree_containers": "nuke"}}}"#)
                .unwrap();
        assert_eq!(cfg.project(demo).containers(), WorktreeContainers::Off);
    }

    /// The QUICK PROMPT's harness: one name, any AGENT KIND's that is on,
    /// read back through the fallback that steps around a harness switched
    /// off since it was chosen.
    #[test]
    fn quick_prompt_kind_offers_every_harness_and_persists() {
        let names: Vec<String> = AgentKind::ALL
            .iter()
            .filter(|k| **k != AgentKind::Custom)
            .map(|k| k.as_str().to_string())
            .collect();
        assert_eq!(agent_kind_names(), names, "one choice per kind");

        let mut cfg = Config::default();
        assert_eq!(cfg.quick_prompt_kind(), AgentKind::Claude);
        let kind = SettingKind::QuickPromptKind;
        assert_eq!(words(cfg.choices(kind)), names);
        cfg.toggle_harness("grok");
        assert!(!words(cfg.choices(kind)).contains(&"grok".into()));
        cfg.choose(kind, "cursor");
        assert_eq!(cfg.value_label(kind), "Cursor");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert_eq!(load_from(&path).quick_prompt_kind(), AgentKind::Cursor);

        // A config predating the key, and a name nothing parses, both read
        // as Claude rather than refusing to launch.
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.quick_prompt_kind(), AgentKind::Claude);
        let cfg: Config = serde_json::from_str(r#"{"quick_prompt_kind":"gemini"}"#).unwrap();
        assert_eq!(cfg.quick_prompt_kind(), AgentKind::Claude);

        // The chosen harness switched off in Settings steps on to the
        // first one still enabled.
        let cfg: Config = serde_json::from_str(
            r#"{"quick_prompt_kind":"codex","codex_enabled":false,"claude_enabled":false}"#,
        )
        .unwrap();
        assert_eq!(cfg.quick_prompt_kind(), AgentKind::Cursor);
    }

    #[test]
    fn harness_toggles_default_on_and_persist() {
        let mut cfg = Config::default();
        assert!(cfg.claude_enabled && cfg.codex_enabled && cfg.cursor_enabled);
        assert!(cfg.opencode_enabled);
        let builtin: Vec<AgentKind> = AgentKind::ALL
            .into_iter()
            .filter(|kind| *kind != AgentKind::Custom)
            .collect();
        assert_eq!(cfg.enabled_kinds(), builtin);
        assert!(
            !cfg.kind_enabled(AgentKind::Custom),
            "a bare Custom kind is never enabled: entries gate themselves"
        );

        cfg.toggle_harness("codex");
        assert!(!cfg.codex_enabled);
        assert!(!cfg.kind_enabled(AgentKind::Codex));
        assert_eq!(
            cfg.enabled_kinds(),
            vec![
                AgentKind::Claude,
                AgentKind::Cursor,
                AgentKind::Grok,
                AgentKind::OpenCode
            ],
            "the disabled kind drops out, order kept"
        );
        assert!(
            !cfg.enabled_kinds().contains(&AgentKind::Custom),
            "a bare Custom kind never lists"
        );
        cfg.toggle_harness("codex");
        assert!(cfg.codex_enabled);
        cfg.toggle_harness("codex");
        assert!(!cfg.codex_enabled);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        let loaded = load_from(&path);
        assert!(loaded.claude_enabled);
        assert!(!loaded.codex_enabled);
        assert!(loaded.cursor_enabled);
        // A config predating the keys offers every built-in harness (a
        // bare Custom kind never lists — entries come from the registry).
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.enabled_kinds().len(), AgentKind::ALL.len() - 1);

        // Every kind off is representable (a hand edit), and reads as empty.
        let cfg: Config = serde_json::from_str(
            r#"{"claude_enabled":false,"codex_enabled":false,"cursor_enabled":false,"opencode_enabled":false,"harnesses":{"grok":{"enabled":false}}}"#,
        )
        .unwrap();
        assert!(cfg.enabled_kinds().is_empty());
    }

    #[test]
    fn grok_is_builtin_and_settings_persist_without_legacy_keys() {
        let mut cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(cfg.offered_harnesses().contains(&(AgentKind::Grok, None)));
        assert_eq!(AgentKind::parse("grok"), Some(AgentKind::Grok));
        assert_eq!(AgentKind::Grok.cli_program(), "grok");
        cfg.set_harness_enabled("grok", false);
        cfg.set_harness_model("grok", "model-id".into());
        cfg.set_harness_effort("grok", "high".into());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        let loaded = load_from(&path);
        assert!(!loaded.kind_enabled(AgentKind::Grok));
        assert_eq!(
            loaded.default_model(AgentKind::Grok).as_deref(),
            Some("model-id")
        );
        assert_eq!(
            loaded.default_effort(AgentKind::Grok).as_deref(),
            Some("high")
        );
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(saved["harnesses"]["grok"]["enabled"], false);
        assert_eq!(saved["harnesses"]["grok"]["model_default"], "model-id");
        assert_eq!(saved["harnesses"]["grok"]["effort_default"], "high");
    }

    /// The browser an account's links open in is `harnesses.<id>.browser`,
    /// round-tripped by a save, and shown on the account's own row and in
    /// its hint; nothing picked writes nothing and says nothing.
    #[test]
    fn each_claude_account_has_its_own_link_browser() {
        crate::open_url::with_installed(&["Chrome"], || {
            let mut cfg: Config = serde_json::from_str(
                r#"{"claude_accounts": [{"id": "claude-b", "config_dir": "~/.claude-b"}]}"#,
            )
            .unwrap();
            let row = AccountRow::Account("claude-b".into());
            cfg.set_link_browser("claude-b", None);
            assert!(!cfg.harnesses.contains_key("claude-b"));
            let hint = cfg.account_hint(&row);
            assert!(hint.ends_with("open in the default browser"), "{hint}");

            cfg.set_link_browser("claude-b", crate::open_url::parse("Chrome Work"));
            let hint = cfg.account_hint(&row);
            assert!(hint.ends_with("open in Chrome · Work"), "{hint}");
            assert_eq!(cfg.link_browser("claude"), None, "its alone");

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            cfg.save_to(&path).unwrap();
            let saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                saved["harnesses"]["claude-b"]["browser"],
                serde_json::json!({"app": "Chrome", "profile": "Work"})
            );
            assert_eq!(
                load_from(&path).link_browser("claude-b"),
                cfg.link_browser("claude-b")
            );
        });
    }

    /// A second Claude account's own entry survives Settings
    /// saving its section — the map is written back typed — and the
    /// account is a place a Claude session can be carried to, and back; a
    /// Codex row has nowhere to go.
    #[test]
    fn a_second_accounts_entry_survives_a_save_and_makes_it_a_target() {
        let mut cfg: Config = serde_json::from_str(
            r#"{"claude_accounts": [{"id": "claude-b", "config_dir": "~/.claude-b"}],
                "harnesses": {"claude-b": {"label": "Claude B"}}}"#,
        )
        .unwrap();
        cfg.set_harness_model("claude-b", "opus".into());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            saved["harnesses"]["claude-b"],
            serde_json::json!({"label": "Claude B", "model_default": "opus"})
        );
        let loaded = load_from(&path);
        let agent = |kind: AgentKind, custom: Option<&str>| orion_core::Agent {
            id: orion_core::AgentId("a".into()),
            worktree_id: orion_core::WorktreeId("w".into()),
            name: "a".into(),
            status: orion_core::AgentStatus::NeedsFeedback,
            archived: false,
            archived_at: 0,
            unseen: false,
            kind,
            custom_harness: custom.map(str::to_string),
            model: None,
            effort: None,
            session_id: Some("sid".into()),
            sort_order: 0,
            status_changed_at: 0,
            alive: true,
            recent_prompts: Vec::new(),
            usage_limit: None,
            automation: None,
        };
        assert_eq!(
            loaded.continue_targets(&agent(AgentKind::Claude, None)),
            vec![("claude-b".to_string(), "Claude B".to_string())]
        );
        assert_eq!(
            loaded.continue_targets(&agent(AgentKind::Claude, Some("claude-b"))),
            vec![("claude".to_string(), "Claude".to_string())]
        );
        assert!(loaded
            .continue_targets(&agent(AgentKind::Codex, None))
            .is_empty());
        let archived = orion_core::Agent {
            archived: true,
            ..agent(AgentKind::Claude, None)
        };
        assert!(loaded.continue_targets(&archived).is_empty());
    }

    #[test]
    fn offered_harnesses_list_usable_entries_in_registry_order() {
        let cfg = Config::default();
        assert_eq!(
            cfg.offered_harnesses(),
            vec![
                (AgentKind::Claude, None),
                (AgentKind::Codex, None),
                (AgentKind::Cursor, None),
                (AgentKind::Grok, None),
                (AgentKind::OpenCode, None),
            ]
        );

        // Disabled and broken entries are out; the tab still lists them
        // (with their reason) so they can be fixed.
        let cfg: Config = serde_json::from_str(
            r#"{"harnesses": {
                "agy": {},
                "off": {"enabled": false},
                "broken": {"env": {"MY-VAR": "x"}}
            }}"#,
        )
        .unwrap();
        let offered = cfg.offered_harnesses();
        assert_eq!(offered.len(), 6);
        assert_eq!(offered[5], (AgentKind::Custom, Some("agy".into())));
        assert_eq!(cfg.agent_value("off", HarnessField::Enabled), "off");
        assert!(
            cfg.agent_hint("broken", HarnessField::Enabled)
                .contains("broken:"),
            "the tab names the reason"
        );

        // An entry is offered only when its program is on PATH, built-ins
        // and customs alike.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("agy"), "").unwrap();
        let hiding = serde_json::from_str::<Config>(
            r#"{"harnesses": {
                "agy": {},
                "definitely-not-on-path": {}
            }}"#,
        )
        .unwrap();
        let offered =
            hiding.offered_harnesses_where(|program| program_on(dir.path().as_os_str(), program));
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0], (AgentKind::Custom, Some("agy".into())));
    }

    /// Safety: one broken `harnesses` entry never takes the rest down.
    /// The picker hides it, the tab shows its reason, and every other
    /// harness launches exactly as before.
    #[test]
    fn a_broken_harness_entry_isolates_itself() {
        let cfg: Config = serde_json::from_str(
            r#"{"harnesses": {
                "codex": {"env": {"1ABC": "x"}},
                "agy": {}
            }}"#,
        )
        .unwrap();
        let offered = cfg.offered_harnesses();
        assert!(
            !offered.iter().any(|(kind, _)| *kind == AgentKind::Codex),
            "the broken built-in hides"
        );
        assert!(
            offered.contains(&(AgentKind::Custom, Some("agy".into()))),
            "the valid newcomer offers"
        );
        assert_eq!(cfg.default_model(AgentKind::Claude), None);
        assert_eq!(cfg.default_model(AgentKind::Codex), None);
        assert!(cfg
            .agent_hint("codex", HarnessField::Enabled)
            .contains("broken:"));
        // The entry still resolves for reads (placeholder-free), while
        // launches refuse it with the reason.
        let codex = cfg.effective_harness_by_id("codex");
        assert!(codex.problem().is_some());
        assert!(
            orion_core::harness::resolve(&cfg.harness_registry(), AgentKind::Codex, None)
                .unwrap_err()
                .contains("env `1ABC`")
        );
    }

    /// Safety: a `harnesses` map that fails to parse costs only its own
    /// key — every other setting keeps its value, and the registry reads
    /// as a fresh install.
    #[test]
    fn an_unreadable_harnesses_map_costs_only_that_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"harnesses": {"claude": {"enabled": "yes"}}, "theme": "ocean"}"#,
        )
        .unwrap();
        let cfg = load_from(&path);
        assert_eq!(cfg.theme, "ocean");
        assert_eq!(cfg.skipped, BTreeSet::from(["harnesses".to_string()]));
        assert!(cfg.harness_registry().iter().all(|entry| entry.enabled));
    }

    #[test]
    fn model_effort_defaults_resolve_and_cycle() {
        let mut cfg = Config::default();
        // "default" everywhere → no flags for any kind.
        assert_eq!(cfg.default_model(AgentKind::Claude), None);
        assert_eq!(cfg.default_effort(AgentKind::Claude), None);
        assert_eq!(cfg.default_model(AgentKind::Codex), None);
        assert_eq!(cfg.default_effort(AgentKind::Codex), None);

        cfg.set_default("claude", HarnessField::Model, "opus");
        cfg.set_default("codex", HarnessField::Effort, "high");
        assert_eq!(
            cfg.default_model(AgentKind::Claude).as_deref(),
            Some("opus")
        );
        assert_eq!(cfg.default_effort(AgentKind::Claude), None);
        assert_eq!(cfg.default_model(AgentKind::Codex), None);
        assert_eq!(
            cfg.default_effort(AgentKind::Codex).as_deref(),
            Some("high")
        );
        assert_eq!(AgentKind::parse("pi"), None, "Pi is gone");
        assert_eq!(AgentKind::parse("muse"), None, "and so is Muse");
        // OpenCode passes a `provider/model` id through verbatim and has
        // no effort key at all: no Effort row to locate.
        assert_eq!(cfg.default_model(AgentKind::OpenCode), None);
        assert_eq!(cfg.default_effort(AgentKind::OpenCode), None);
        cfg.set_default("opencode", HarnessField::Model, "anthropic/claude-sonnet-5");
        assert_eq!(
            cfg.default_model(AgentKind::OpenCode).as_deref(),
            Some("anthropic/claude-sonnet-5")
        );
        assert_eq!(cfg.default_effort(AgentKind::OpenCode), None);
        assert_eq!(AgentKind::parse("opencode"), Some(AgentKind::OpenCode));
        assert_eq!(AgentKind::OpenCode.cli_program(), "opencode");
        assert!(cfg.agent_fields("opencode").contains(&HarnessField::Model));
        assert!(
            !cfg.agent_fields("opencode").contains(&HarnessField::Effort),
            "no Effort row"
        );
        cfg.choose_agent("claude", HarnessField::Effort, "max");
        assert_eq!(cfg.agent_value("claude", HarnessField::Effort), "max");
        cfg.set_default("claude", HarnessField::Effort, DEFAULT_CHOICE);
        // Cursor: the family is the model; the effort only counts when
        // that family ships it.
        assert_eq!(cfg.default_model(AgentKind::Cursor), None);
        assert_eq!(cfg.default_effort(AgentKind::Cursor), None);
        cfg.set_default("cursor", HarnessField::Effort, "high");
        assert_eq!(
            cfg.default_effort(AgentKind::Cursor),
            None,
            "no family, no suffix to join"
        );
        cfg.set_default("cursor", HarnessField::Model, "claude-opus-5");
        assert_eq!(
            cfg.default_model(AgentKind::Cursor).as_deref(),
            Some("claude-opus-5")
        );
        assert_eq!(
            cfg.default_effort(AgentKind::Cursor).as_deref(),
            Some("high")
        );
        cfg.set_default("cursor", HarnessField::Effort, "max");
        assert_eq!(
            cfg.default_effort(AgentKind::Cursor).as_deref(),
            Some("high"),
            "Opus 5 has no max variant and no bare id: its fallback launches"
        );
        cfg.set_default("cursor", HarnessField::Model, "gpt-5.3-codex");
        assert_eq!(
            cfg.default_effort(AgentKind::Cursor),
            None,
            "a family with a bare id: default really is no suffix"
        );
        cfg.set_default("cursor", HarnessField::Effort, "high-fast");
        assert_eq!(
            cfg.default_effort(AgentKind::Cursor).as_deref(),
            Some("high-fast")
        );

        // Settings offers the same lists the submenus show.
        assert_eq!(
            words(cfg.agent_choices("claude", HarnessField::Model)),
            model_choices(AgentKind::Claude, None)
        );
        cfg.choose_agent("claude", HarnessField::Model, "fable");
        assert_eq!(cfg.stored("claude", HarnessField::Model), "fable");
    }

    /// Cursor's efforts are its model's: none until one is picked, and a
    /// new model keeps the effort only when it has it too.
    #[test]
    fn cursor_settings_rows_follow_the_family() {
        let mut cfg = Config::default();
        let efforts = |cfg: &Config| words(cfg.agent_choices("cursor", HarnessField::Effort));
        let effort = |cfg: &Config| cfg.stored("cursor", HarnessField::Effort);
        assert_eq!(cfg.agent_value("cursor", HarnessField::Effort), "n/a");
        assert!(efforts(&cfg).is_empty());
        cfg.choose_agent("cursor", HarnessField::Model, "auto");
        assert!(efforts(&cfg).is_empty());
        // No bare id, so the effort lands on its fallback at once.
        cfg.choose_agent("cursor", HarnessField::Model, "claude-fable-5");
        assert_eq!(effort(&cfg), "high");
        cfg.choose_agent("cursor", HarnessField::Effort, "max");
        cfg.choose_agent("cursor", HarnessField::Model, "claude-fable-5-thinking");
        assert_eq!(effort(&cfg), "max", "a shared effort survives");
        // Opus 5 has no max: back to its fallback.
        cfg.choose_agent("cursor", HarnessField::Model, "claude-opus-5");
        assert_eq!(effort(&cfg), "high");
        assert!(
            efforts(&cfg).contains(&"high-fast".into()),
            "-fast rides in the effort"
        );
        // A family with a bare id offers default again.
        cfg.choose_agent("cursor", HarnessField::Model, "gpt-5.3-codex");
        assert!(efforts(&cfg).contains(&DEFAULT_CHOICE.into()));
    }

    #[test]
    fn fit_effort_resolves_cursor_pairs() {
        let cursor = orion_core::harness::builtin("cursor").unwrap();
        let fit = |m: Option<&str>, e: Option<&str>| fit_effort_in(&cursor, m, e.map(String::from));
        assert_eq!(fit(None, Some("high")), None, "no family, nothing to join");
        assert_eq!(fit(Some("default"), Some("high")), None);
        assert_eq!(
            fit(Some("auto"), Some("high")),
            None,
            "auto has no variants"
        );
        assert_eq!(fit(Some("nope"), Some("high")), None);
        assert_eq!(fit(Some("gpt-5.3-codex"), None), None, "bare id exists");
        assert_eq!(fit(Some("gpt-5.3-codex"), Some("bogus")), None);
        assert_eq!(
            fit(Some("gpt-5.3-codex"), Some("fast")).as_deref(),
            Some("fast")
        );
        assert_eq!(fit(Some("claude-fable-5"), None).as_deref(), Some("high"));
        assert_eq!(
            fit(Some("claude-fable-5"), Some("default")).as_deref(),
            Some("high")
        );
        assert_eq!(
            fit(Some("claude-fable-5"), Some("MAX ")).as_deref(),
            Some("max")
        );
        assert_eq!(
            fit(Some("gpt-5.5"), Some("xhigh")).as_deref(),
            Some("high"),
            "spelled extra-high there"
        );
        assert_eq!(
            fit(Some("gpt-5.5"), Some("extra-high-fast")).as_deref(),
            Some("extra-high-fast")
        );
        let codex = orion_core::harness::builtin("codex").unwrap();
        assert_eq!(
            fit_effort_in(&codex, None, Some("high".into())).as_deref(),
            Some("high"),
            "claude/codex pass through"
        );
    }

    /// `claude_models` is hand-edited only: empty by default, written back
    /// as `[]` so the key is discoverable, and read back verbatim — a
    /// Bedrock id or an org's full model name survives the round trip.
    #[test]
    fn claude_models_key_round_trips_and_defaults_empty() {
        assert!(Config::default().claude_models.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        Config::default().save_to(&path).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["claude_models"], serde_json::json!([]));

        std::fs::write(
            &path,
            r#"{"claude_models": ["claude-sonnet-5", "us.anthropic.claude-opus-5-v1:0"]}"#,
        )
        .unwrap();
        let cfg = load_from(&path);
        assert_eq!(
            cfg.claude_models,
            vec![
                "claude-sonnet-5".to_string(),
                "us.anthropic.claude-opus-5-v1:0".to_string()
            ]
        );
        cfg.save_to(&path).unwrap();
        assert_eq!(load_from(&path).claude_models, cfg.claude_models);
    }

    #[test]
    fn save_persists_model_effort_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut cfg = Config::default();
        cfg.set_default("claude", HarnessField::Model, "sonnet");
        cfg.set_default("codex", HarnessField::Effort, "xhigh");
        cfg.set_default("cursor", HarnessField::Model, "gpt-5.6-sol");
        cfg.set_default("cursor", HarnessField::Effort, "none");
        cfg.save_to(&path).unwrap();
        let reread = load_from(&path);
        assert_eq!(reread.stored("claude", HarnessField::Model), "sonnet");
        assert_eq!(reread.stored("claude", HarnessField::Effort), "default");
        assert_eq!(reread.stored("codex", HarnessField::Model), "default");
        assert_eq!(reread.stored("codex", HarnessField::Effort), "xhigh");
        assert_eq!(reread.stored("cursor", HarnessField::Model), "gpt-5.6-sol");
        assert_eq!(reread.stored("cursor", HarnessField::Effort), "none");
        let saved = read_json_file(&path);
        assert_eq!(saved["harnesses"]["claude"]["model_default"], "sonnet");
        assert!(saved.get("claude_model").is_none(), "{saved}");
    }

    /// An account added since starts on `default` for its model and
    /// effort, whatever the default account's are, and keeps its own
    /// through a change to Claude's.
    #[test]
    fn an_account_never_follows_another_accounts_model() {
        let mut cfg = Config::default();
        cfg.claude_accounts
            .push(orion_core::claude_account::ClaudeAccount {
                id: "claude-2".into(),
                config_dir: "~/.claude-2".into(),
                name: String::new(),
                enabled: true,
            });
        cfg.set_default("claude", HarnessField::Model, "opus");
        cfg.set_default("claude", HarnessField::Effort, "xhigh");
        let two = cfg.effective_harness_by_id("claude-2");
        assert_eq!((two.default_model(), two.default_effort()), (None, None));
        cfg.set_default("claude-2", HarnessField::Model, "sonnet");
        cfg.set_default("claude", HarnessField::Model, "haiku");
        assert_eq!(
            cfg.effective_harness_by_id("claude-2").default_model(),
            Some("sonnet")
        );
    }

    /// ONE STORE PER ACCOUNT, from a file shaped like one a two-account
    /// user's older release wrote: the default account's flat model and
    /// effort and its `harnesses` label, the other account's `name` and
    /// its own effort, the model it followed the default account on. Each
    /// account comes out with its model, effort and name in its own
    /// `harnesses` entry — every one as it launched before — the `⌘N`
    /// default on the same account, and the save after drops the flat
    /// keys and the entry's `name`. A later change to one account's model
    /// leaves the other's alone.
    #[test]
    fn each_accounts_model_effort_and_name_move_into_its_own_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
              "claude_accounts": [{"config_dir": "~/.claude-engineering-riplo-ai",
                                   "id": "claude-engineering-riplo-ai", "name": "Riplo"}],
              "claude_effort": "xhigh", "claude_enabled": true, "claude_model": "opus",
              "codex_effort": "default", "codex_enabled": false, "codex_model": "default",
              "cursor_effort": "default", "cursor_enabled": true, "cursor_model": "auto",
              "opencode_enabled": false, "opencode_model": "default",
              "harnesses": {"claude": {"label": "Personal"},
                            "claude-engineering-riplo-ai": {"effort_default": "medium"},
                            "grok": {"enabled": false}},
              "quick_prompt_kind": "claude-engineering-riplo-ai",
              "future_key": 1
            }"#,
        )
        .unwrap();
        let riplo = "claude-engineering-riplo-ai";
        let before = |cfg: &Config| {
            let row = cfg.effective_harness_by_id(riplo);
            (row.model.default.clone(), row.effort.default.clone())
        };
        let cfg = load_from(&path);
        assert!(cfg.skipped.is_empty(), "{:?}", cfg.skipped);
        assert_eq!(before(&cfg), ("opus".into(), "medium".into()));
        let claude = cfg.effective_harness_by_id("claude");
        assert_eq!(
            (
                claude.model.default.as_str(),
                claude.effort.default.as_str()
            ),
            ("opus", "xhigh")
        );
        assert_eq!(cfg.stored("cursor", HarnessField::Model), "auto");
        assert_eq!(cfg.harnesses[riplo].label.as_deref(), Some("Riplo"));
        assert_eq!(cfg.harnesses["claude"].label.as_deref(), Some("Personal"));
        assert_eq!(
            cfg.quick_prompt_harness(),
            (AgentKind::Claude, Some(riplo.to_string())),
            "⌘N stays on the same account"
        );
        assert!(!cfg.harnesses.contains_key("codex"), "nothing to say there");

        cfg.save_to(&path).unwrap();
        let saved = read_json_file(&path);
        for key in [
            "claude_model",
            "claude_effort",
            "codex_model",
            "cursor_model",
            "opencode_model",
        ] {
            assert!(saved.get(key).is_none(), "`{key}` is spent: {saved}");
        }
        assert_eq!(
            saved["harnesses"][riplo],
            serde_json::json!({"label": "Riplo", "model_default": "opus", "effort_default": "medium"})
        );
        assert_eq!(
            saved["harnesses"]["claude"],
            serde_json::json!({"label": "Personal", "model_default": "opus", "effort_default": "xhigh"})
        );
        assert_eq!(
            saved["claude_accounts"],
            serde_json::json!([{"id": riplo, "config_dir": "~/.claude-engineering-riplo-ai"}])
        );
        assert_eq!(saved["claude_enabled"], true, "the switches stay put");
        assert_eq!(saved["future_key"], 1);

        let mut cfg = load_from(&path);
        assert_eq!(before(&cfg), ("opus".into(), "medium".into()), "once");
        cfg.set_default("claude", HarnessField::Model, "sonnet");
        assert_eq!(before(&cfg).0, "opus", "one account's model is its own");
    }

    #[test]
    fn save_patches_known_keys_and_keeps_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
  "animations": false,
  "future_daemon_flag": true,
  "session_idle_timeout": "15m"
}
"#,
        )
        .unwrap();

        let mut cfg = load_from(&path);
        assert!(!cfg.animations);
        cfg.spotify = false;
        cfg.animations = true;
        cfg.save_to(&path).unwrap();

        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["spotify"], false);
        assert_eq!(saved["animations"], true);
        assert_eq!(
            saved["session_idle_timeout"], "15m",
            "a key this build no longer reads is kept as written"
        );
        assert_eq!(saved["future_daemon_flag"], true);
    }

    #[test]
    fn a_setting_is_declared_once() {
        let mut kinds: Vec<String> = all_settings().map(|s| format!("{:?}", s.kind)).collect();
        let total = kinds.len();
        kinds.sort();
        kinds.dedup();
        assert_eq!(kinds.len(), total, "a kind repeats");
    }

    /// General's rows under their four headings, and a project's.
    #[test]
    fn general_has_four_groups_and_a_project_its_rows() {
        let general: Vec<(&str, &str)> = GENERAL_SETTINGS
            .iter()
            .map(|s| (s.group, s.label))
            .collect();
        assert_eq!(
            general,
            [
                ("Launching", "New agents on"),
                ("Launching", "Follow new session"),
                ("Launching", "Open files in"),
                ("Launching", "Stop idle stacks after"),
                ("Sounds", "Turn finished"),
                ("Sounds", "Needs you"),
                ("Look", "Theme"),
                ("Look", "Animations"),
                ("Look", "Spotify in footer"),
                ("Dictation", "Dictation"),
                ("Dictation", "Microphone"),
            ]
        );
        let project: Vec<&str> = PROJECT_SETTINGS.iter().map(|s| s.label).collect();
        assert_eq!(
            project,
            [
                "What it is",
                "Base branch",
                "On worktree delete",
                "Linear key",
                "Link to meeting takeaways",
                "Learn from merged PRs"
            ]
        );
    }

    /// A CLI added in config.json has its rows in Settings, but the effort
    /// it doesn't take, and the picker offers it after the built-ins, all
    /// with no code change.
    #[test]
    fn a_registry_entry_gets_its_rows_and_its_place_in_the_picker() {
        with_empty_config(|| {
            let mut cfg: Config = serde_json::from_str(
                r#"{"harnesses": {
                    "agy": {"model_default": "big-1", "models": [{"id": "big-1"}, {"id": "big-2"}]}
                }}"#,
            )
            .unwrap();
            assert_eq!(
                cfg.agent_fields("agy"),
                [HarnessField::Enabled, HarnessField::Model]
            );
            assert_eq!(cfg.agent_value("agy", HarnessField::Model), "big-1");
            assert_eq!(
                cfg.offered_harnesses().last(),
                Some(&(AgentKind::Custom, Some("agy".to_string())))
            );
            // What its model row is set to goes to the map entry a save
            // persists.
            let models = words(cfg.agent_choices("agy", HarnessField::Model));
            assert_eq!(models, [DEFAULT_CHOICE, "big-1", "big-2"]);
            cfg.choose_agent("agy", HarnessField::Model, "big-2");
            assert_eq!(cfg.harnesses["agy"].model_default.as_deref(), Some("big-2"));
        });
    }

    #[test]
    fn keybindings_round_trip_through_the_config_file() {
        let mut cfg = Config::default();
        assert!(cfg.keybindings.is_empty(), "no overrides out of the box");
        cfg.keybindings = BTreeMap::from([("quit".into(), "f9".into())]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        let reloaded = load_from(&path);
        assert_eq!(
            reloaded.keybindings.get("quit").map(String::as_str),
            Some("f9")
        );
        assert_eq!(
            reloaded.keymap().lookup(
                crate::keymap::Scope::Global,
                &crate::keymap::KeyChord::parse("f9").unwrap()
            ),
            Some(crate::keymap::Action::Quit)
        );
        // A config predating the key still gets the full default keymap.
        let old: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(
            old.keymap().label(crate::keymap::Action::Quit),
            Keymap::default().label(crate::keymap::Action::Quit)
        );
    }

    /// What the connections' rows say out of the box.
    #[test]
    fn the_connections_rows_read_as_words() {
        let mut cfg = Config::default();
        let rows: Vec<(&str, String)> = AWAY_SETTINGS
            .iter()
            .chain(SLACK_SETTINGS)
            .map(|spec| (spec.label, cfg.value_label(spec.kind)))
            .collect();
        let want = [
            ("Away when the screen locks", "on"),
            ("Away after no keys or mouse", "10 minutes"),
            ("Away by hand", "⌘⇧A"),
            ("Send to your phone while away", "questions, plans, crashes"),
            ("Quiet hours", "22:00 to 07:00"),
            ("Workspace", NOT_CONNECTED),
            ("Direct messages", "every message"),
            ("Mentions of you", "every channel"),
            ("Threads you're in", "new replies"),
            ("Channels, every message", "none"),
            ("Keywords", "none"),
            ("Banner and sound", "DMs and mentions"),
        ];
        assert_eq!(rows, want.map(|(l, v)| (l, v.to_string())).to_vec());
        for spec in GITHUB_LINEAR_SETTINGS {
            assert_eq!(cfg.value_label(spec.kind), "on");
            cfg.toggle(spec.kind);
        }
        assert!(!cfg.inbox.code_reviews && !cfg.inbox.linear_mentions);
    }

    /// MICROSOFT 365's switches sit under its account, the first two on,
    /// and flip `microsoft.footer_meeting`, `microsoft.takeaways` and
    /// `microsoft.takeaways_every_meeting`.
    #[test]
    fn microsoft_rows_switch_their_keys() {
        let rows: Vec<(&str, SettingKind)> = MICROSOFT_SETTINGS
            .iter()
            .map(|spec| (spec.label, spec.kind))
            .collect();
        assert_eq!(
            rows,
            [
                ("Account", SettingKind::Connection(Connection::Microsoft)),
                (
                    "Next meeting in the footer",
                    SettingKind::MicrosoftFooterMeeting
                ),
                (
                    "Takeaways from Teams transcripts",
                    SettingKind::MicrosoftTakeaways
                ),
                (
                    "Read every Teams meeting",
                    SettingKind::MicrosoftEveryMeeting
                ),
            ]
        );
        let mut cfg = Config::default();
        assert_eq!(cfg.value_label(SettingKind::MicrosoftFooterMeeting), "on");
        cfg.toggle(SettingKind::MicrosoftFooterMeeting);
        assert!(!cfg.microsoft.footer_meeting);
        assert_eq!(cfg.value_label(SettingKind::MicrosoftFooterMeeting), "off");
        cfg.toggle(SettingKind::MicrosoftTakeaways);
        assert!(!cfg.microsoft.takeaways);
        assert_eq!(cfg.value_label(SettingKind::MicrosoftEveryMeeting), "off");
        cfg.toggle(SettingKind::MicrosoftEveryMeeting);
        assert!(cfg.microsoft.takeaways_every_meeting);
    }

    /// A project's **Link to meeting takeaways** is on until switched off,
    /// and its **What it is** is typed; neither leaves an entry while on
    /// its default, and both round-trip.
    #[test]
    fn project_takeaways_and_about_round_trip() {
        let repo = Path::new("/code/web");
        let fresh = ProjectSettings::default();
        assert!(fresh.takeaways);
        assert_eq!(fresh.value_label(SettingKind::TakeawaysLink), "on");
        assert_eq!(
            fresh.value_label(SettingKind::About),
            crate::projects::NOT_WRITTEN
        );
        assert!(SettingKind::About.is_text() && SettingKind::About.is_project());
        assert!(SettingKind::TakeawaysLink.is_project());

        let mut cfg = Config::default();
        cfg.toggle_project(repo, SettingKind::TakeawaysLink);
        assert!(cfg.set_project_text(repo, SettingKind::About, "  The web app.  "));
        let web = cfg.project(repo);
        assert!(!web.takeaways);
        assert_eq!(web.about, "The web app.");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        let saved = read_json_file(&path);
        assert_eq!(
            saved["projects"]["/code/web"],
            serde_json::json!({"takeaways": false, "about": "The web app."})
        );
        assert_eq!(load_from(&path).project(repo), web);

        // Back on the defaults, the entry goes.
        cfg.toggle_project(repo, SettingKind::TakeawaysLink);
        cfg.set_project_text(repo, SettingKind::About, "");
        assert!(cfg.projects.is_empty());
    }

    /// **Learn from merged PRs** is off for a repo with no harvested pages
    /// and on for one that has them, until switched; an entry is kept only
    /// while it differs from that.
    #[test]
    fn project_knowledge_is_opt_in_unless_the_repo_has_pages() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        let harvested = dir.path().join("harvested");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::create_dir_all(harvested.join(crate::knowledge::store::DIR)).unwrap();
        assert!(SettingKind::Knowledge.is_project());

        let mut cfg = Config::default();
        assert!(!cfg.knowledge_on(&plain));
        assert!(cfg.knowledge_on(&harvested));

        cfg.toggle_project(&plain, SettingKind::Knowledge);
        cfg.toggle_project(&harvested, SettingKind::Knowledge);
        assert!(cfg.knowledge_on(&plain));
        assert!(!cfg.knowledge_on(&harvested));
        assert_eq!(cfg.project(&plain).knowledge, Some(true));
        assert_eq!(cfg.project(&harvested).knowledge, Some(false));

        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        assert_eq!(load_from(&path).project(&plain), cfg.project(&plain));

        cfg.toggle_project(&plain, SettingKind::Knowledge);
        cfg.toggle_project(&harvested, SettingKind::Knowledge);
        assert!(cfg.projects.is_empty(), "back on what the checkout implies");
    }

    /// DICTATION's **Microphone** opens on auto — the built-in mic when
    /// paired headphones took the default input — offers its
    /// standing choices, keeps a device named by hand, and a config from
    /// before it reads as auto.
    #[test]
    fn dictation_mic_row_defaults_to_auto() {
        let mut cfg = Config::default();
        assert_eq!(cfg.value_label(SettingKind::DictationMic), "auto");
        assert_eq!(
            words(cfg.choices(SettingKind::DictationMic))[..3],
            ["auto", "built-in", "system"]
        );
        cfg.choose(SettingKind::DictationMic, "system");
        assert_eq!(cfg.dictation_mic, "system");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"dictation_mic": "Studio Display Microphone"}"#).unwrap();
        assert_eq!(
            load_from(&path).value_label(SettingKind::DictationMic),
            "Studio Display Microphone"
        );
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(load_from(&path).dictation_mic, "auto");
    }

    /// **Stop idle stacks after** opens on 2h, offers its spans, and
    /// shows a hand-typed one as written.
    #[test]
    fn idle_stack_stop_row_offers_its_spans() {
        let mut cfg = Config::default();
        assert_eq!(cfg.value_label(SettingKind::IdleStackStop), "2h");
        assert_eq!(
            words(cfg.choices(SettingKind::IdleStackStop)),
            IDLE_STOP_CHOICES
        );
        cfg.choose(SettingKind::IdleStackStop, "4h");
        assert_eq!(cfg.stacks.idle_stop, "4h");
        cfg.stacks.idle_stop = "90M".into();
        assert_eq!(cfg.value_label(SettingKind::IdleStackStop), "90m");
    }

    /// The AWAY AND PHONE and SLACK rows pick and type as their values say.
    #[test]
    fn away_and_slack_rows_pick_and_type() {
        let mut cfg = Config::default();
        let idle = SettingKind::Away(AwayField::Idle);
        assert_eq!(
            labels(cfg.choices(idle))[..2],
            ["never", "5 minutes"].map(String::from)
        );
        cfg.choose(idle, "15");
        assert_eq!(cfg.away.idle_minutes, 15);
        let phone = SettingKind::Away(AwayField::Phone);
        cfg.choose(phone, "questions, plans, crashes, finished turns");
        assert!(cfg.away.phone.contains(&PhoneKind::Done));
        cfg.choose(phone, "nothing");
        assert!(cfg.away.phone.is_empty());
        cfg.choose(SettingKind::Slack(SlackField::Banner), "every message");
        assert_eq!(cfg.slack.banner, BannerWhen::Every);

        let quiet = SettingKind::Away(AwayField::Quiet);
        assert!(quiet.is_text() && !quiet.is_project());
        cfg.set_text(quiet, "23:00-6:30").unwrap();
        assert_eq!(cfg.value_label(quiet), "23:00 to 06:30");
        assert_eq!(cfg.text_value(quiet), "23:00 to 06:30");
        assert!(cfg.set_text(quiet, "late").is_err());
        cfg.set_text(quiet, "").unwrap();
        assert_eq!(cfg.value_label(quiet), "off");
        let channels = SettingKind::Slack(SlackField::Channels);
        cfg.set_text(channels, "eng, #deploys,,").unwrap();
        assert_eq!(cfg.slack.channels, ["#eng", "#deploys"]);
        assert_eq!(cfg.text_value(channels), "#eng, #deploys");
    }

    /// The Connections keys default as the design says, a file without
    /// them loads those defaults, and a file with them round-trips.
    #[test]
    fn connections_keys_default_and_round_trip() {
        let old: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(old.away, AwaySettings::default());
        assert!(old.away.screen_lock);
        assert_eq!(old.away.idle_minutes, 10);
        assert_eq!(
            old.away.phone,
            [PhoneKind::Question, PhoneKind::Plan, PhoneKind::Crash]
        );
        assert_eq!(
            old.away.quiet,
            Some(("22:00".to_string(), "07:00".to_string()))
        );
        assert!(old.slack.dms && old.slack.mentions && old.slack.threads);
        assert_eq!(old.slack.banner, BannerWhen::DmsAndMentions);
        assert_eq!(old.microsoft.tenant, "organizations");
        assert!(old.microsoft.client_id.is_empty());
        assert!(old.microsoft.footer_meeting && old.microsoft.takeaways);
        assert!(old.inbox.code_reviews && old.inbox.linear_mentions);

        // One key set inside a section leaves the rest on their defaults.
        let partial: Config = serde_json::from_str(
            r##"{"away": {"idle_minutes": 5}, "slack": {"channels": ["#eng"]}}"##,
        )
        .unwrap();
        assert_eq!(partial.away.idle_minutes, 5);
        assert!(partial.away.screen_lock);
        assert_eq!(partial.slack.channels, ["#eng"]);
        assert!(partial.slack.dms);

        let mut cfg = Config {
            away: AwaySettings {
                screen_lock: false,
                idle_minutes: 30,
                phone: vec![PhoneKind::Crash],
                quiet: None,
            },
            ..Config::default()
        };
        cfg.slack.keywords = vec!["deploy".into()];
        cfg.slack.banner = BannerWhen::Never;
        cfg.microsoft.client_id = "abc".into();
        cfg.microsoft.tenant = "t-1".into();
        cfg.inbox.linear_mentions = false;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save_to(&path).unwrap();
        let saved = read_json_file(&path);
        assert_eq!(saved["away"]["quiet"], serde_json::Value::Null);
        assert_eq!(saved["slack"]["banner"], "never");
        assert_eq!(saved["away"]["phone"], serde_json::json!(["crash"]));
        let reloaded = load_from(&path);
        assert!(reloaded.skipped.is_empty(), "{:?}", reloaded.skipped);
        assert_eq!(reloaded.away, cfg.away);
        assert_eq!(reloaded.slack, cfg.slack);
        assert_eq!(reloaded.microsoft, cfg.microsoft);
        assert_eq!(reloaded.inbox, cfg.inbox);
    }

    #[test]
    fn save_creates_file_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.json");
        Config::default().save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["follow_new_session"], true);
        assert_eq!(saved["spotify"], true);
        assert!(saved.get("session_idle_timeout").is_none());
    }
}
