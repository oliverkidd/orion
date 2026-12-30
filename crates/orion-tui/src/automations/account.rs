//! THE BACKGROUND ACCOUNT: the Claude account everything orion runs on its
//! own goes through — the bug fixer's, feature builder's and blue sky
//! builder's sessions, the knowledge harvest and backfill, and their
//! one-shot model asks (a ticket's intake, the week in review, the meeting
//! takeaways). **Background account** in Settings › Factory,
//! `automations.account` in `config.json`: one of the Claude accounts that
//! are on, or none — the default agent. Its page in Settings › Accounts is
//! tagged `background`.
//!
//! - **The order.** The account picked, then every other Claude account in
//!   the order Settings lists them ([`in_order`]). Work runs on the first
//!   not at its usage limit ([`limit`]): an ask moves down it inside
//!   `oneshot::run_in`, a session launches on it ([`of_preset`]). Once the
//!   account picked resets, new work goes back to it. A preset that pins
//!   an account starts from that one instead; one that pins another
//!   harness keeps it.
//! - **A session the limit stops** is carried to the next account by the
//!   daemon's **Continue on** (`ClientRequest::ContinueAgentOn`), its
//!   conversation with it, and told to carry on ([`carry_on`]). It stays
//!   there. Only sessions an automation started are moved, never yours.
//! - **Every account at its limit**: background work waits
//!   (`super::paused`) until the first resets, and sessions stopped
//!   meanwhile go on from there.
//! - **Picking another** changes where new work starts. Sessions already
//!   running stay where they are.
//!
//! The PR FIXER has no account of its own: a fresh fixer runs on its
//! branch's (`pr_fixer::launch_of`), and shares only the way past a limit
//! ([`with_room`]).

use std::collections::HashMap;

use chrono::Local;
use orion_core::harness::HarnessDescriptor;
use orion_core::{Agent, AgentId, AgentKind, ClientRequest};

use super::limit::{self, Pause};
use super::Automation;
use crate::agent_presets::AgentPreset;
use crate::app::App;
use crate::config::Config;
use crate::flash::Flash;
use crate::oneshot::Account;
use crate::quick_prompt::{QuickLaunch, QuickTarget};

/// What the setting reads with no account chosen.
pub const DEFAULT_AGENT: &str = "Default agent";

/// What a session stopped by a usage limit is told once it has room again.
pub const CARRY_ON: &str = "A usage limit stopped you, and you have room again now. Carry on from where you left off. If a plan or a question of yours was waiting for the owner, put it to them again.";

/// How long a session sent on is given to show it moved, before the next
/// account is tried.
const MOVE_WAIT_MS: i64 = 30 * 1000;
/// A session is picked up again on its own account only this soon after
/// the reset: one left stopped longer is the owner's to pick up.
const RESUME_WITHIN_MS: i64 = orion_core::clock::DAY_MS;

/// The app's half of the background account (`Engine::account`).
#[derive(Debug, Default)]
pub struct State {
    /// The accounts at their limit, as the last tick read them.
    pub held: Vec<Pause>,
    /// Every account is at its limit: the first to reset. Nothing starts.
    pub paused: Option<Pause>,
    /// Where background work was last said to run.
    said: Said,
    /// Sessions stopped by a limit and sent on, until they are at work.
    sent: HashMap<AgentId, Sent>,
}

/// Where background work was last said to run.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
enum Said {
    /// On the account picked: the usual, not said.
    #[default]
    Picked,
    /// On this one, the account picked being at its limit.
    On(String),
    /// Nowhere: every account is at its limit.
    Nowhere,
}

/// A stopped session sent on: where it was tried, and when last.
#[derive(Debug)]
struct Sent {
    /// The stop it was sent on from.
    stopped_at: i64,
    from: String,
    at_ms: i64,
    tried: Vec<String>,
}

// ---- the setting ----

/// The Claude account `automations.account` names, while it is one that
/// is on. None for the default agent — or an account switched off or gone
/// since, which falls back to it.
pub fn chosen(cfg: &Config) -> Option<HarnessDescriptor> {
    let id = cfg.automations.account.as_deref()?.trim();
    let all = cfg.harness_registry();
    orion_core::harness::usable(&all)
        .into_iter()
        .find(|entry| entry.id == id && entry.is_claude_account())
        .cloned()
}

/// Every Claude account that is on, in the order Settings lists them.
fn accounts(cfg: &Config) -> Vec<HarnessDescriptor> {
    cfg.offered_harnesses()
        .into_iter()
        .map(|(kind, custom)| cfg.effective_harness(kind, custom.as_deref()))
        .filter(HarnessDescriptor::is_claude_account)
        .collect()
}

/// What **Background account** steps through: the default agent (None),
/// then every Claude account, by registry id.
pub fn choices(cfg: &Config) -> Vec<Option<String>> {
    let ids = accounts(cfg).into_iter().map(|entry| Some(entry.id));
    std::iter::once(None).chain(ids).collect()
}

/// What the setting reads as: the account's label, or [`DEFAULT_AGENT`].
pub fn label(cfg: &Config) -> String {
    chosen(cfg).map_or_else(
        || DEFAULT_AGENT.to_string(),
        |entry| entry.display_label().to_string(),
    )
}

/// [`label`] for the setting's row, with where background work runs while
/// the account picked is at its limit.
pub fn shown(app: &App, cfg: &Config) -> String {
    let label = label(cfg);
    let held = &app.automations.account.held;
    if held.is_empty() {
        return label;
    }
    let Some(pick) = picked(cfg).filter(|e| is_held(held, &e.id)) else {
        return label;
    };
    match first_with_room(cfg, pick.clone(), held) {
        on if on.id == pick.id => format!("{label} · at its limit"),
        on => format!("{label} · at its limit, on {}", on.display_label()),
    }
}

/// Set **Background account** to `choice` — None for the default agent.
/// New work starts there; sessions already running stay where they are.
pub fn set(app: &mut App, choice: Option<String>) {
    super::view::change_settings(app, |s| s.account = choice);
    app.automations.account.said = Said::Picked;
    app.dirty = true;
}

/// The Claude account background work starts from: the one picked, else
/// the default agent's (`Config::review_account`).
pub fn picked(cfg: &Config) -> Option<HarnessDescriptor> {
    chosen(cfg).or_else(|| cfg.review_account(""))
}

// ---- the order ----

/// The accounts work that starts on `first` runs on, best first: it, then
/// every other Claude account that is on, in the order Settings lists
/// them.
fn in_order(cfg: &Config, first: HarnessDescriptor) -> Vec<HarnessDescriptor> {
    let mut order = accounts(cfg);
    order.retain(|e| e.id != first.id);
    order.insert(0, first);
    order
}

/// [`in_order`] for an ask through `ask`, as asks name accounts.
pub fn asks_in_order(cfg: &Config, ask: &Account) -> Vec<Account> {
    let mut order: Vec<Account> = accounts(cfg).iter().map(Account::of).collect();
    order.retain(|a| !a.same_login(ask));
    order.insert(0, ask.clone());
    order
}

fn is_held(held: &[Pause], id: &str) -> bool {
    held.iter().any(|p| p.account == id)
}

/// The first account of [`in_order`] from `first` not in `held`; `first`
/// itself when all are, or when it is no Claude account.
fn first_with_room(cfg: &Config, first: HarnessDescriptor, held: &[Pause]) -> HarnessDescriptor {
    if !first.is_claude_account() || !is_held(held, &first.id) {
        return first;
    }
    in_order(cfg, first.clone())
        .into_iter()
        .find(|entry| !is_held(held, &entry.id))
        .unwrap_or(first)
}

/// The harness `(kind, custom)`, or the next account in order while it is
/// a Claude account at its limit.
fn harness_with_room(
    cfg: &Config,
    (kind, custom): (AgentKind, Option<String>),
) -> (AgentKind, Option<String>) {
    let entry = cfg.effective_harness(kind, custom.as_deref());
    let held = limit::held();
    if !entry.is_claude_account() || !is_held(&held, &entry.id) {
        return (kind, custom);
    }
    first_with_room(cfg, entry, &held).session_kind()
}

// ---- launches ----

/// The harness a background session launches on under a preset that
/// follows: the background account's, else the default agent's — the next
/// account with room while that is at its limit.
pub fn harness(cfg: &Config) -> (AgentKind, Option<String>) {
    let pick = chosen(cfg).map_or_else(|| cfg.quick_prompt_harness(), |e| e.session_kind());
    harness_with_room(cfg, pick)
}

/// `QuickLaunch::of_preset` for an automation: on [`harness`] under a
/// preset that follows, on the one it pins — or the next account with
/// room — under one that pins.
pub fn of_preset(target: QuickTarget, preset: AgentPreset, cfg: &Config) -> QuickLaunch {
    if preset.follows_box() {
        let (kind, custom) = harness(cfg);
        let on = QuickLaunch::of_kind(target.clone(), kind, custom, None, None, cfg);
        return QuickLaunch::of_preset(target, preset, Some(&on), cfg);
    }
    let pinned = (preset.kind, preset.custom_harness.clone());
    let (kind, custom_harness) = harness_with_room(cfg, pinned);
    let preset = AgentPreset {
        kind,
        custom_harness,
        ..preset
    };
    QuickLaunch::of_preset(target, preset, None, cfg)
}

/// What a session launches as: harness, custom harness, model, effort.
pub type Launch = (AgentKind, Option<String>, Option<String>, Option<String>);

/// `launch` as it is, or — on a Claude account at its limit — on the next
/// one with room, its model and effort kept where that offers them.
pub fn with_room(cfg: &Config, launch: Launch) -> Launch {
    let (kind, custom, model, effort) = launch;
    let to = harness_with_room(cfg, (kind, custom.clone()));
    if to == (kind, custom.clone()) {
        return (kind, custom, model, effort);
    }
    let entry = cfg.effective_harness(to.0, to.1.as_deref());
    let model = model.filter(|m| entry.offers_model(m));
    let effort = effort.filter(|e| entry.offers_effort(e));
    (to.0, to.1, model, effort)
}

// ---- the limits ----

/// The registry id of the account or harness `agent` runs on.
fn account_of(agent: &Agent) -> &str {
    orion_core::harness::registry_id(agent.kind, agent.custom_harness.as_deref())
}

/// Whether the account `agent` runs on is at its limit, as the last tick
/// read it.
pub fn at_limit(app: &App, agent: &Agent) -> bool {
    is_held(&app.automations.account.held, account_of(agent))
}

/// The hold a session stopped on its account's usage limit puts on that
/// account, its reset read as of when it stopped. None for one that
/// isn't stopped on one, or isn't on a Claude account.
fn stop_of(cfg: &Config, agent: &Agent) -> Option<Pause> {
    let limit = agent.limit_reached()?;
    let entry = cfg.effective_harness(agent.kind, agent.custom_harness.as_deref());
    if !entry.is_claude_account() {
        return None;
    }
    let said = limit
        .message
        .clone()
        .unwrap_or_else(|| limit.label().to_string());
    let stopped = chrono::TimeZone::timestamp_millis_opt(&Local, agent.status_changed_at)
        .single()
        .unwrap_or_else(Local::now);
    Some(Pause::of(&entry.id, &Account::of(&entry), &said, stopped))
}

/// The first tick's turn, before any runner's: accounts that sessions
/// stopped on are held until they reset, where background work runs now is
/// said when that changes, and the automations' stopped sessions go on.
pub fn tick(app: &mut App, out: &mut Vec<ClientRequest>) {
    // Every turn of the automations: THE CONFIG CACHE, not a parse.
    let cfg = Config::cached();
    let stops: Vec<(AgentId, Pause)> = app
        .tree
        .agents
        .iter()
        .filter_map(|a| Some((a.id.clone(), stop_of(&cfg, a)?)))
        .collect();
    let now = Local::now().timestamp_millis();
    let mut held = limit::held();
    for (_, stop) in &stops {
        if stop.until_ms > now && !is_held(&held, &stop.account) {
            tracing::warn!("background: a session stopped: {}", stop.line(Local::now()));
            limit::note(stop);
            held.push(stop.clone());
        }
    }
    let all = all_held(&cfg, &held).unwrap_or_default();
    let state = &mut app.automations.account;
    state.paused = limit::next_reset(&all).cloned();
    state.held = held;
    say_where(app, &cfg, &all);
    carry_on(app, &cfg, &stops, now, out);
}

/// The holds on the Claude accounts that are on, when `held` has every
/// one of them.
pub fn all_held(cfg: &Config, held: &[Pause]) -> Option<Vec<Pause>> {
    // The usual: no account to look up.
    if held.is_empty() {
        return None;
    }
    let on = accounts(cfg);
    let hold = |e: &HarnessDescriptor| held.iter().find(|p| p.account == e.id).cloned();
    let all: Option<Vec<Pause>> = on.iter().map(hold).collect();
    all.filter(|all| !all.is_empty())
}

/// Say where background work runs when a limit moves it: once each time
/// it moves on, stops, or comes back. `all`: every account's hold, when
/// each has one.
fn say_where(app: &mut App, cfg: &Config, all: &[Pause]) {
    let state = &app.automations.account;
    if state.held.is_empty() && state.said == Said::Picked {
        return;
    }
    let Some(pick) = picked(cfg) else {
        return;
    };
    let now = Local::now();
    let on = first_with_room(cfg, pick.clone(), &state.held);
    let (said, flash) = if let Some(line) = limit::all_line(all, now) {
        let text = format!("{line}: background work waits until then");
        (Said::Nowhere, Flash::setup(text))
    } else if on.id == pick.id {
        let text = format!("Background work is back on {}", pick.display_label());
        (Said::Picked, Flash::note(text))
    } else {
        let hold = state.held.iter().find(|p| p.account == pick.id);
        let line = hold.map(|p| p.line(now)).unwrap_or_default();
        let text = format!("{line}: background work runs on {}", on.display_label());
        (Said::On(on.id), Flash::note(text))
    };
    if said != state.said {
        app.automations.account.said = said;
        app.flash = Some(flash);
        app.dirty = true;
    }
}

/// Send each automation's session in `stops` on: to the next account in
/// order with room while its own is at its limit, or on its own once that
/// has reset. One that doesn't get there in [`MOVE_WAIT_MS`] — the daemon
/// refused — is tried on the account after.
fn carry_on(
    app: &mut App,
    cfg: &Config,
    stops: &[(AgentId, Pause)],
    now: i64,
    out: &mut Vec<ClientRequest>,
) {
    let mut sent = std::mem::take(&mut app.automations.account.sent);
    sent.retain(|id, _| stops.iter().any(|(stopped, _)| stopped == id));
    for (id, stop) in stops {
        let Some(agent) = app.tree.agents.iter().find(|a| &a.id == id).cloned() else {
            continue;
        };
        let Some(which) = super::kind_of(&agent).filter(|_| agent.session_id.is_some()) else {
            continue;
        };
        let mut tried = Vec::new();
        if let Some(last) = sent
            .get(id)
            .filter(|s| s.stopped_at == agent.status_changed_at && s.from == stop.account)
        {
            if now - last.at_ms < MOVE_WAIT_MS {
                continue;
            }
            tried = last.tried.clone();
        }
        let Some(to) = next_for(app, cfg, which, &agent, stop, &tried, now) else {
            continue;
        };
        if to.id == stop.account {
            crate::event_loop::send_turn(app, id, CARRY_ON.to_string(), false, out);
        } else {
            let (id, harness) = (id.clone(), to.id.clone());
            crate::event_loop::send(app, out, |req_id| ClientRequest::ContinueAgentOn {
                req_id,
                id,
                harness,
                then: Some(CARRY_ON.to_string()),
            });
            app.flash = Some(Flash::working(format!(
                "{} hit {}'s limit: carrying on on {}",
                agent.name,
                stop.label,
                to.display_label()
            )));
        }
        tried.push(to.id);
        sent.insert(
            id.clone(),
            Sent {
                stopped_at: agent.status_changed_at,
                from: stop.account.clone(),
                at_ms: now,
                tried,
            },
        );
        app.dirty = true;
    }
    app.automations.account.sent = sent;
}

/// Where `agent`, stopped by `stop`, goes on now, of the accounts not in
/// `tried`. None: nowhere yet.
fn next_for(
    app: &App,
    cfg: &Config,
    which: Automation,
    agent: &Agent,
    stop: &Pause,
    tried: &[String],
    now: i64,
) -> Option<HarnessDescriptor> {
    let held = &app.automations.account.held;
    let own = cfg.effective_harness(agent.kind, agent.custom_harness.as_deref());
    if !is_held(held, &stop.account) {
        let fresh = now - stop.until_ms < RESUME_WITHIN_MS;
        return Some(own).filter(|e| fresh && !tried.contains(&e.id));
    }
    // The PR fixer has no account picked: the list, from its top.
    let first = match which {
        Automation::PrFixer => own,
        _ => picked(cfg).unwrap_or(own),
    };
    in_order(cfg, first)
        .into_iter()
        .filter(|e| e.id != stop.account && e.takes_claude_sessions())
        .find(|e| !is_held(held, &e.id) && !tried.contains(&e.id))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::automations::may_start;
    use crate::oneshot::Reply;
    use orion_core::{AgentStatus, UsageLimit, WorktreeId};

    /// The Claude accounts `cfg` turns on, in the order they are listed.
    fn ids(cfg: &Config) -> Vec<String> {
        choices(cfg).into_iter().flatten().collect()
    }

    /// A config with two Claude accounts beside the default one, in
    /// `dir`: `claude-work` and `claude-personal`.
    fn two_accounts(dir: &std::path::Path) -> String {
        let work = dir.join("work");
        let personal = dir.join("personal");
        serde_json::json!({
            "claude_accounts": [
                {"id": "claude-work", "config_dir": work.to_str().unwrap(), "name": "Work"},
                {"id": "claude-personal", "config_dir": personal.to_str().unwrap(), "name": "Personal"},
            ]
        })
        .to_string()
    }

    fn in_config<T>(f: impl FnOnce(&std::path::Path) -> T) -> T {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, two_accounts(dir.path())).unwrap();
        crate::agent_presets::with_presets_path(dir.path().join("agent_presets.json"), || {
            crate::config::with_config_path(path, || {
                limit::with_file(dir.path().join("limits.json"), || f(dir.path()))
            })
        })
    }

    pub(crate) fn session(id: &str, status: AgentStatus, on: Option<&str>) -> Agent {
        Agent {
            id: AgentId(id.into()),
            worktree_id: WorktreeId("w".into()),
            name: id.into(),
            status,
            archived: false,
            archived_at: 0,
            unseen: false,
            status_changed_at: 0,
            kind: AgentKind::Claude,
            custom_harness: on.map(str::to_string),
            model: None,
            effort: None,
            session_id: Some(format!("sid-{id}")),
            sort_order: 0,
            alive: true,
            recent_prompts: Vec::new(),
            usage_limit: None,
            automation: Some("bug_fixer".into()),
        }
    }

    fn save_choice(choice: Option<&str>) {
        let mut cfg = Config::load();
        cfg.automations.account = choice.map(str::to_string);
        cfg.try_save().unwrap();
    }

    #[test]
    fn the_setting_offers_the_default_agent_and_every_account() {
        in_config(|_| {
            let cfg = Config::load();
            assert_eq!(
                ids(&cfg),
                ["claude", "claude-work", "claude-personal"],
                "as Settings lists them"
            );
            assert_eq!(choices(&cfg)[0], None);
            assert_eq!(label(&cfg), DEFAULT_AGENT);
            assert_eq!(chosen(&cfg), None);
            save_choice(Some("claude-work"));
            let cfg = Config::load();
            assert_eq!(chosen(&cfg).map(|e| e.id).as_deref(), Some("claude-work"));
            assert!(label(&cfg).starts_with("Work"), "{}", label(&cfg));
            // An account that is gone falls back to the default agent.
            save_choice(Some("claude-gone"));
            assert_eq!(chosen(&Config::load()), None);
        });
    }

    /// The setting decides the account of every launch and ask under a
    /// preset that follows; a preset that pins an account keeps it.
    #[test]
    fn the_setting_decides_the_account_for_launches_and_asks() {
        in_config(|dir| {
            let follows = crate::agent_presets::system(Automation::BugFixer.preset());
            assert!(follows.follows_box());
            let target = QuickTarget::Worktree(WorktreeId("w".into()));
            let cfg = Config::load();
            let before = of_preset(target.clone(), follows.clone(), &cfg);
            assert_eq!(
                (before.kind, before.custom.clone()),
                cfg.quick_prompt_harness()
            );
            let asked = crate::oneshot::background_account(&cfg).unwrap();
            assert_eq!(asked, crate::oneshot::default_account(&cfg).unwrap());

            save_choice(Some("claude-work"));
            let cfg = Config::load();
            let work_dir = dir.join("work").display().to_string();
            // A session launch.
            let launch = of_preset(target.clone(), follows.clone(), &cfg);
            assert_eq!(launch.kind, AgentKind::Claude);
            assert_eq!(launch.custom.as_deref(), Some("claude-work"));
            assert_eq!(
                harness(&cfg),
                (AgentKind::Claude, Some("claude-work".into()))
            );
            // The asks: intake, the harvest, the week in review.
            let asked = crate::oneshot::background_account(&cfg).unwrap();
            assert!(
                asked
                    .env
                    .iter()
                    .any(|(k, v)| k == "CLAUDE_CONFIG_DIR" && *v == work_dir),
                "{asked:?}"
            );
            assert_eq!(
                crate::oneshot::account_for(&cfg, &follows),
                Some(asked.clone())
            );
            assert_ne!(crate::oneshot::default_account(&cfg), Some(asked));
            // A preset that pins another account keeps it.
            let pinned = AgentPreset {
                kind: AgentKind::Claude,
                custom_harness: Some("claude-personal".into()),
                follow_box: Some(false),
                ..follows.clone()
            };
            let launch = of_preset(target, pinned.clone(), &cfg);
            assert_eq!(launch.custom.as_deref(), Some("claude-personal"));
            let asked = crate::oneshot::account_for(&cfg, &pinned).unwrap();
            assert!(
                asked.env.iter().any(|(_, v)| v.contains("personal")),
                "{asked:?}"
            );
        });
    }

    /// Hold account `id` for `hours`, as a limit read off it would.
    fn hold(cfg: &Config, id: &str, hours: i64) -> Pause {
        let entry = cfg.effective_harness_by_id(id);
        let now = Local::now();
        let pause = Pause {
            until_ms: (now + chrono::Duration::hours(hours)).timestamp_millis(),
            ..Pause::of(id, &Account::of(&entry), "You've hit your limit", now)
        };
        limit::note(&pause);
        pause
    }

    /// `id`'s session, stopped by a limit on account `on` just now that
    /// resets in `hours`.
    fn stopped(id: &str, on: Option<&str>, hours: i64) -> Agent {
        let mut agent = session(id, AgentStatus::NeedsFeedback, on);
        agent.usage_limit = Some(UsageLimit {
            reason: orion_core::LimitReason::RateLimit,
            message: Some(format!("You've hit your limit · resets in {hours}h")),
        });
        agent.status_changed_at = Local::now().timestamp_millis();
        agent
    }

    /// Where each session in `out` was sent, all told to carry on.
    fn moves(out: &[ClientRequest]) -> Vec<(&str, &str)> {
        out.iter()
            .map(|req| match req {
                ClientRequest::ContinueAgentOn {
                    id, harness, then, ..
                } => {
                    assert_eq!(then.as_deref(), Some(CARRY_ON));
                    (id.0.as_str(), harness.as_str())
                }
                other => panic!("only moves: {other:?}"),
            })
            .collect()
    }

    fn flash_of(app: &App) -> &str {
        app.flash.as_deref().unwrap_or_default()
    }

    /// The account picked first, then the rest as Settings lists them,
    /// whichever was picked: launches and asks step past the ones at their
    /// limit, down that one order, and go back once the pick has room.
    #[test]
    fn past_a_limit_work_follows_the_order_accounts_are_listed_in() {
        in_config(|_| {
            let on = |cfg: &Config| {
                let (kind, custom) = harness(cfg);
                orion_core::harness::registry_id(kind, custom.as_deref()).to_string()
            };
            let order = |pick: &str| {
                save_choice(Some(pick));
                let cfg = Config::load();
                let ids = in_order(&cfg, picked(&cfg).unwrap()).into_iter();
                ids.map(|e| e.id).collect::<Vec<_>>()
            };
            assert_eq!(
                order("claude-personal"),
                ["claude-personal", "claude", "claude-work"]
            );
            assert_eq!(
                order("claude-work"),
                ["claude-work", "claude", "claude-personal"]
            );

            let cfg = Config::load();
            let ask = crate::oneshot::background_account(&cfg).unwrap();
            let asks = asks_in_order(&cfg, &ask);
            assert_eq!(asks.len(), 3, "each account once: {asks:?}");
            assert_eq!(asks[0], ask);
            assert_eq!(asks[1], Account::of(&cfg.effective_harness_by_id("claude")));

            assert_eq!(on(&cfg), "claude-work");
            hold(&cfg, "claude-work", 5);
            assert_eq!(on(&cfg), "claude");
            hold(&cfg, "claude", 5);
            assert_eq!(on(&cfg), "claude-personal");
            hold(&cfg, "claude-personal", 5);
            assert_eq!(on(&cfg), "claude-work", "nowhere to go: where it was");
            hold(&cfg, "claude-work", -1);
            hold(&cfg, "claude", -1);
            assert_eq!(on(&cfg), "claude-work", "reset: back on the pick");

            // A preset that pins an account at its limit steps down too.
            let pinned = AgentPreset {
                kind: AgentKind::Claude,
                custom_harness: Some("claude-personal".into()),
                follow_box: Some(false),
                ..crate::agent_presets::system(Automation::BugFixer.preset())
            };
            let target = QuickTarget::Worktree(WorktreeId("w".into()));
            assert_eq!(of_preset(target, pinned, &cfg).custom, None);
        });
    }

    /// A launch keeps its account until that is at its limit, then takes
    /// its model along; another harness has nowhere to go.
    #[test]
    fn a_launch_moves_only_off_an_account_at_its_limit() {
        in_config(|_| {
            let cfg = Config::load();
            let on = |id: Option<&str>| {
                let custom = id.map(str::to_string);
                (AgentKind::Claude, custom, Some("opus".into()), None)
            };
            assert_eq!(
                with_room(&cfg, on(Some("claude-work"))),
                on(Some("claude-work"))
            );
            hold(&cfg, "claude-work", 5);
            assert_eq!(with_room(&cfg, on(Some("claude-work"))), on(None));
            let codex: Launch = (AgentKind::Codex, None, None, None);
            assert_eq!(with_room(&cfg, codex.clone()), codex);
        });
    }

    /// A background session a limit stops goes to the next account, told
    /// to carry on, and new work starts there — never yours, nor one whose
    /// turn a limit didn't end. Refused there, it is tried on the one
    /// after.
    #[test]
    fn a_session_at_the_limit_carries_on_on_the_next_account() {
        in_config(|_| {
            save_choice(Some("claude-work"));
            let mut app = App::new();
            let mut yours = stopped("yours", Some("claude-work"), 5);
            yours.automation = None;
            app.tree.agents = vec![
                stopped("bug", Some("claude-work"), 5),
                yours,
                session("asking", AgentStatus::NeedsFeedback, Some("claude-work")),
                session("busy", AgentStatus::Running, Some("claude-work")),
            ];
            let mut out = Vec::new();
            tick(&mut app, &mut out);
            assert_eq!(moves(&out), [("bug", "claude")]);
            assert!(
                flash_of(&app).contains("carrying on on"),
                "{}",
                flash_of(&app)
            );
            assert!(may_start_with(&mut app), "the next account has room");
            assert!(shown(&app, &Config::load()).contains("at its limit, on"));
            assert!(at_limit(&app, &app.tree.agents[0]));

            // On its way: not sent twice.
            out.clear();
            tick(&mut app, &mut out);
            assert!(out.is_empty(), "{out:?}");
            // Never got there: the one after.
            let sent = app.automations.account.sent.values_mut().next().unwrap();
            sent.at_ms -= MOVE_WAIT_MS;
            tick(&mut app, &mut out);
            assert_eq!(moves(&out), [("bug", "claude-personal")]);
            // Nowhere left to try.
            out.clear();
            let sent = app.automations.account.sent.values_mut().next().unwrap();
            sent.at_ms -= MOVE_WAIT_MS;
            tick(&mut app, &mut out);
            assert!(out.is_empty(), "{out:?}");

            // There and at work: forgotten.
            app.tree.agents[0] = session("bug", AgentStatus::Running, None);
            tick(&mut app, &mut out);
            assert!(app.automations.account.sent.is_empty());
            assert!(out.is_empty());
        });
    }

    /// [`may_start`] under a cap of one, with nothing else at work.
    fn may_start_with(app: &mut App) -> bool {
        let agents = std::mem::take(&mut app.tree.agents);
        let may = may_start(app);
        app.tree.agents = agents;
        may
    }

    /// Every account at its limit: nothing starts, said once with the
    /// first to reset; a session stopped goes on once one has room — on
    /// its own account when that is the one.
    #[test]
    fn with_every_account_at_its_limit_work_waits_for_the_first_reset() {
        in_config(|_| {
            save_choice(Some("claude-work"));
            let cfg = Config::load();
            hold(&cfg, "claude", 9);
            let first = hold(&cfg, "claude-personal", 3);
            let mut app = App::new();
            app.tree.agents = vec![stopped("bug", Some("claude-work"), 5)];
            let mut out = Vec::new();
            tick(&mut app, &mut out);
            assert!(out.is_empty(), "{out:?}");
            assert_eq!(
                app.automations.account.paused.as_ref().map(|p| &p.account),
                Some(&first.account)
            );
            assert!(!may_start_with(&mut app));
            let said = flash_of(&app).to_string();
            assert!(
                said.starts_with("Every Claude account is at its limit"),
                "{said}"
            );
            assert!(said.contains("resets first"), "{said}");
            app.flash = None;
            tick(&mut app, &mut out);
            assert!(app.flash.is_none(), "said once");

            // Its own account resets: told to carry on where it is.
            app.tree.agents[0].status_changed_at -= 5 * 60 * 60 * 1000 + 1;
            hold(&cfg, "claude-work", -1);
            tick(&mut app, &mut out);
            assert!(matches!(
                out.as_slice(),
                [ClientRequest::SendTurn { id, text, .. }] if id.0 == "bug" && text == CARRY_ON
            ));
            assert!(app.automations.account.paused.is_none());
            assert!(flash_of(&app).starts_with("Background work is back on"));
            out.clear();
            tick(&mut app, &mut out);
            assert!(out.is_empty(), "told once");

            // One left stopped for days is yours to pick up.
            let mut old = App::new();
            old.tree.agents = vec![stopped("old", Some("claude-work"), 5)];
            old.tree.agents[0].status_changed_at -= 3 * orion_core::clock::DAY_MS;
            tick(&mut old, &mut out);
            assert!(out.is_empty(), "{out:?}");
        });
    }

    /// Picking another account moves nothing already running.
    #[test]
    fn picking_another_account_leaves_running_sessions_where_they_are() {
        in_config(|_| {
            let mut app = App::new();
            app.tree.agents = vec![session("idle", AgentStatus::Finished, Some("claude-work"))];
            set(&mut app, Some("claude-personal".into()));
            let cfg = Config::load();
            assert_eq!(cfg.automations.account.as_deref(), Some("claude-personal"));
            let mut out = Vec::new();
            tick(&mut app, &mut out);
            assert!(out.is_empty(), "{out:?}");
        });
    }

    /// A refused ask holds the account it was asked through, whichever
    /// that is, and only for a usage limit.
    #[test]
    fn a_refused_ask_holds_its_account() {
        in_config(|_| {
            let cfg = Config::load();
            let work = Account::of(&cfg.effective_harness_by_id("claude-work"));
            assert_eq!(limit::note_refusal(&work, "Not logged in"), None);
            assert!(!limit::waits("You've hit your limit · resets in 2h"));
            let held =
                limit::note_refusal(&work, "You've hit your limit · resets in 2h").expect("held");
            assert_eq!(held.account, "claude-work");
            assert_eq!(limit::held(), [held]);
            let limited = "You've hit your limit · resets in 2h";
            assert!(!limit::waits(limited), "others have room");
            hold(&cfg, "claude", 3);
            hold(&cfg, "claude-personal", 3);
            assert!(limit::waits(limited));
            assert!(!limit::waits("Not logged in"));
        });
    }

    /// An ask refused at a usage limit is asked again on the next account
    /// in order, the reply naming the one that answered; an account at its
    /// limit isn't asked again; any other failure is the ask's own; and
    /// with every account at its limit that is what it says.
    #[test]
    fn a_refused_ask_is_answered_by_the_next_account() {
        in_config(|_| {
            let cfg = Config::load();
            let account = |id: &str| Account::of(&cfg.effective_harness_by_id(id));
            let (work, personal) = (account("claude-work"), account("claude-personal"));
            let limited = "You've hit your weekly limit · resets in 9h";
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            // Personal says `answer`, the others are at their limit: what
            // came back, and who was asked.
            let ask = |answer: Result<&str, &str>| {
                let asked = std::cell::RefCell::new(Vec::new());
                let one = |on: Account| {
                    let answer = match on == personal {
                        true => answer,
                        false => Err(limited),
                    };
                    asked.borrow_mut().push(on);
                    let reply = answer.map_err(str::to_string).map(|text| Reply {
                        text: text.into(),
                        cost: None,
                        account: Account::default(),
                    });
                    std::future::ready(reply)
                };
                let reply = runtime.block_on(crate::oneshot::past_limits(&work, one));
                (reply, asked.into_inner())
            };
            let (reply, asked) = ask(Ok("hello"));
            let reply = reply.expect("personal answers");
            assert_eq!(reply.text, "hello");
            assert_eq!(reply.account, personal);
            assert_eq!(asked, [work.clone(), account("claude"), personal.clone()]);
            assert_eq!(ask(Ok("hello")).1, std::slice::from_ref(&personal));

            let (reply, _) = ask(Err("Not logged in"));
            assert_eq!(reply, Err("Not logged in".to_string()));
            assert_eq!(limit::held().len(), 2);

            let why = ask(Err(limited)).0.unwrap_err();
            assert!(
                why.starts_with("Every Claude account is at its limit"),
                "{why}"
            );
            assert!(limit::waits(&why));
            assert!(ask(Ok("hello")).1.is_empty(), "none has room");
        });
    }

    /// Hold every account of a config of their own while `f` runs, then
    /// let them go for `after`.
    pub(crate) fn with_all_held(f: impl FnOnce(), after: impl FnOnce()) {
        in_config(|_| {
            let cfg = Config::load();
            for id in ids(&cfg) {
                hold(&cfg, &id, 5);
            }
            f();
            for id in ids(&cfg) {
                hold(&cfg, &id, -1);
            }
            after();
        });
    }
}
