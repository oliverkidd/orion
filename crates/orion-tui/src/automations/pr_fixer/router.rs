//! The FIX ROUTER: one branch, one agent. Everything the PR fixer sends
//! about a pull request — a breakage ([`Work::Fix`]), the owner's review
//! comments, Cubic's findings ([`cubic_turn`]) or a reply from a card
//! ([`Work::Words`]) — goes where
//! [`route`] says:
//!
//! 1. an `autofix-<n>` already live on the branch: a breakage waits for
//!    it (nothing is sent twice); words queue for it;
//! 2. the branch's own agent ([`branch_agent`]), idle and under
//!    [`CONTEXT_LIMIT`] of its window ([`context_used`]): a new turn
//!    (`event_loop::send_turn`), which tells it to finish any work it is
//!    partway through for the pull request first and push the two
//!    together ([`IN_PROGRESS_RULE`]);
//! 3. that agent busy — at work, starting, or waiting on the owner: the
//!    work is queued and routed again once it is idle ([`deliver_queued`]);
//! 4. that agent too full, its context unreadable, its account at its
//!    usage limit, or no agent at all: a fresh `autofix-<n>` with a
//!    handover ([`handover`]) — the last two things the old agent said, and
//!    the plan as approved. The footer and the log say which ([`Why`]).
//!
//! How full an agent's context is comes off its transcript, read on the
//! blocking pool ([`measure`]) and kept for [`CONTEXT_TTL`]: until it is
//! in, the work waits for that agent like any other queued work. And from
//! the moment a fresh fixer is launched until it shows in the tree (or
//! [`LAUNCH_WAIT`] passes), later work for its pull request waits for it
//! rather than launch a second one ([`Route::Launching`]).

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

use orion_core::{AgentId, AgentStatus, ClientRequest, ProjectId};
use serde_json::Value;

use super::{AutofixForm, Issue};
use crate::app::App;
use crate::automations::account;
use crate::flash::Flash;
use crate::pr_review::github::ReviewThread;
use crate::pull_request::{OpenPr, PrDetail};
use crate::ui::truncate;

/// Past this share of its model's window, the branch's agent hands over to
/// a fresh fixer rather than take another turn.
pub const CONTEXT_LIMIT: f64 = 0.85;
/// A model's context window, in tokens: [`WINDOW_1M`] when its id says
/// `[1m]`.
pub const WINDOW: u64 = 200_000;
pub const WINDOW_1M: u64 = 1_000_000;
/// How much of a transcript's end is read for its last usage and words.
const TAIL_BYTES: u64 = 1024 * 1024;
/// The most of each handed-over message, and of the plan, put in a prompt.
const HANDOVER_CHARS: usize = 4_000;
const PLAN_CHARS: usize = 12_000;
/// The heading of the comment the PR body track posts with the approved
/// plan.
const PLAN_HEADING: &str = "Plan as approved";
/// How long a measured context is trusted before it is read again.
pub const CONTEXT_TTL: Duration = Duration::from_secs(60);
/// A measurement that has not landed by now is asked for again.
const MEASURE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a launched fresh fixer is waited for to show in the tree.
pub const LAUNCH_WAIT: Duration = Duration::from_secs(2 * 60);
/// What an agent ends each comment it posts on a pull request with:
/// it posts through the owner's `gh`, so this is how its words are told
/// from the owner's ([`owner_comments`]).
pub const AGENT_MARKER: &str = "<!-- orion:agent -->";
/// The line every orion prompt that may have an agent comment on a pull
/// request carries.
pub const MARKER_RULE: &str = "End every comment or reply you post on the pull request with the line `<!-- orion:agent -->`, so orion can tell your words from the owner's.";

/// How full an agent's context was, and the last two things it said, as
/// its transcript read at `at` ([`measure`]).
#[derive(Debug, Clone)]
pub struct Context {
    pub at: Instant,
    /// None: no transcript to read, or no usage in it.
    pub used: Option<f64>,
    pub said: Vec<String>,
}

/// A fresh fixer launched for a pull request, not in the tree yet.
#[derive(Debug, Clone)]
pub struct Launch {
    pub at: Instant,
    pub project: ProjectId,
    pub branch: String,
    pub number: u64,
    /// The `autofix-<n>`s on the branch before it: the new one is the one
    /// not among them.
    pub before: Vec<AgentId>,
}

/// Why a fresh fixer goes in rather than the branch's own agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// No session works on the branch.
    NoAgent,
    /// Its agent's context is this full, in percent.
    Full(u8),
    /// How full its agent's context is can't be read.
    Unread,
    /// Its agent's account is at its usage limit.
    AtLimit,
}

impl Why {
    /// The reason, its agent called `name`.
    fn says(self, name: &str) -> String {
        match self {
            Why::NoAgent => "no session works on its branch".into(),
            Why::Full(used) => format!("{name}'s context is {used}% full"),
            Why::Unread => format!("{name}'s context can't be read"),
            Why::AtLimit => format!("{name}'s account is at its limit"),
        }
    }
}

/// Where work on a pull request goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// An `autofix-<n>` is already live on the branch.
    FixerLive(AgentId),
    /// The branch's own agent, idle with room: a new turn.
    Turn(AgentId),
    /// The branch's agent is busy: queued until it is idle.
    Queue(AgentId),
    /// A fresh `autofix-<n>`, handed over from the branch's agent (None:
    /// there was none).
    Fresh { from: Option<AgentId>, why: Why },
    /// The branch's agent is idle, but how full its context is has not
    /// been read lately: [`measure`] it, and wait.
    Measure(AgentId),
    /// A fresh `autofix-<n>` was launched for this pull request and is
    /// not in the tree yet: wait for it.
    Launching,
}

/// Where work on pull request `number` (`url`), on `branch` of `project`,
/// goes now. Reads nothing off the disk.
pub fn route(app: &App, project: &ProjectId, branch: &str, number: u64, url: &str) -> Route {
    if let Some(fixer) = super::fixer(app, project, branch, number) {
        return Route::FixerLive(fixer.id.clone());
    }
    if launch_pending(app, url) {
        return Route::Launching;
    }
    let Some(agent) = branch_agent(app, project, branch) else {
        return Route::Fresh {
            from: None,
            why: Why::NoAgent,
        };
    };
    if busy(agent) {
        return Route::Queue(agent.id.clone());
    }
    let Some(context) = cached(app, &agent.id) else {
        return Route::Measure(agent.id.clone());
    };
    let why = if account::at_limit(app, agent) {
        Why::AtLimit
    } else {
        match context.used {
            Some(used) if used < CONTEXT_LIMIT => return Route::Turn(agent.id.clone()),
            Some(used) => Why::Full((used * 100.0).round() as u8),
            None => Why::Unread,
        }
    };
    Route::Fresh {
        from: Some(agent.id.clone()),
        why,
    }
}

/// `agent`'s context as last measured, while it is under [`CONTEXT_TTL`]
/// old.
pub fn cached<'a>(app: &'a App, agent: &AgentId) -> Option<&'a Context> {
    app.autofix
        .context
        .get(agent)
        .filter(|c| c.at.elapsed() < CONTEXT_TTL)
}

/// Read how full `agent`'s context is off its transcript — on the
/// blocking pool, and inline where there is none (the unit tests) —
/// unless a read is already out.
pub fn measure(app: &mut App, agent: &AgentId) {
    let out = app
        .autofix
        .measuring
        .get(agent)
        .is_some_and(|at| at.elapsed() < MEASURE_TIMEOUT);
    if out {
        return;
    }
    let Some(row) = app.tree.agents.iter().find(|a| &a.id == agent).cloned() else {
        return;
    };
    app.autofix.measuring.insert(agent.clone(), Instant::now());
    match app.view_jobs.clone() {
        Some(jobs) => jobs.run(move || {
            let (used, said) = read_context(&row);
            Some(crate::view_jobs::Answer::FixerContext {
                agent: row.id,
                used,
                said,
            })
        }),
        None => {
            let (used, said) = read_context(&row);
            land_context(app, row.id, used, said);
        }
    }
}

/// [`measure`]'s answer, kept for [`CONTEXT_TTL`].
pub(crate) fn land_context(app: &mut App, agent: AgentId, used: Option<f64>, said: Vec<String>) {
    app.autofix.measuring.remove(&agent);
    app.autofix.context.insert(
        agent,
        Context {
            at: Instant::now(),
            used,
            said,
        },
    );
    app.dirty = true;
}

/// How full `agent`'s context is and its last two messages, off the
/// tail of its transcript. Disk work: never on the UI thread.
fn read_context(agent: &orion_core::Agent) -> (Option<f64>, Vec<String>) {
    let Some(tail) = transcript_tail(agent) else {
        return (None, Vec::new());
    };
    (
        context_in(&tail, agent.model.as_deref()),
        last_said(&tail, 2),
    )
}

/// The last [`TAIL_BYTES`] of `agent`'s transcript.
fn transcript_tail(agent: &orion_core::Agent) -> Option<String> {
    super::transcript_of(agent, None).and_then(|path| tail(&path, TAIL_BYTES))
}

/// Whether a fresh fixer launched for `url` is still on its way: launched
/// under [`LAUNCH_WAIT`] ago, and not in the tree yet.
pub fn launch_pending(app: &App, url: &str) -> bool {
    app.autofix
        .launches
        .get(url)
        .is_some_and(|l| l.at.elapsed() < LAUNCH_WAIT && !launched(app, l))
}

/// Whether the fixer `launch` started is in the tree.
fn launched(app: &App, launch: &Launch) -> bool {
    autofix_ids(app, &launch.project, &launch.branch, launch.number)
        .iter()
        .any(|id| !launch.before.contains(id))
}

/// Every `autofix-<number>` on `branch` of `project`, archived or not.
fn autofix_ids(app: &App, project: &ProjectId, branch: &str, number: u64) -> Vec<AgentId> {
    let name = super::agent_name(number);
    app.tree
        .agents
        .iter()
        .filter(|a| a.name == name && super::on_branch(app, a, project, branch))
        .map(|a| a.id.clone())
        .collect()
}

/// The branch's own agent: the session most recently at work in one of
/// `project`'s checkouts of `branch`, archived ones aside — the builder,
/// or the fixer that took over from it.
pub fn branch_agent<'a>(
    app: &'a App,
    project: &ProjectId,
    branch: &str,
) -> Option<&'a orion_core::Agent> {
    app.tree
        .agents
        .iter()
        .filter(|a| !a.archived && super::works_on(app, a, project, branch))
        .max_by_key(|a| super::last_at_work(a))
}

/// Starting, at work, or waiting on the owner: not taking a new turn now.
/// One left at a usage limit ([`left_at_limit`]) is none of these.
pub fn busy(agent: &orion_core::Agent) -> bool {
    !left_at_limit(agent)
        && matches!(
            agent.status,
            AgentStatus::Fresh | AgentStatus::Running | AgentStatus::NeedsFeedback
        )
}

/// Stopped at a usage limit with nothing to carry it on. One an automation
/// started goes on by itself, up to a day past the reset
/// (`automations::account`); after that it waits for the owner.
pub fn left_at_limit(agent: &orion_core::Agent) -> bool {
    agent.limit_reached().is_some() && crate::automations::kind_of(agent).is_none()
}

/// [`context_used`] on a transcript's `tail`: the newest assistant
/// message's `usage`, as (input + cache read + cache creation) / the
/// window of the model that answered it. That message's own model id
/// (`claude-opus-5-5`) decides over the session's `model`, often an alias
/// (`opus`); a `[1m]` on the session's model still counts. A window the
/// usage has already passed was never that window: it is a million.
pub fn context_in(tail: &str, model: Option<&str>) -> Option<f64> {
    let line = tail
        .lines()
        .rev()
        .filter_map(own_line)
        .filter(|line| line_type(line) == Some("assistant"))
        .find(|line| line.pointer("/message/usage").is_some())?;
    let usage = line.pointer("/message/usage")?;
    let tokens = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let used = tokens("input_tokens")
        + tokens("cache_read_input_tokens")
        + tokens("cache_creation_input_tokens");
    let served = line.pointer("/message/model").and_then(Value::as_str);
    let mut size = window(served.or(model));
    if model.is_some_and(says_1m) || used > size {
        size = WINDOW_1M;
    }
    Some(used as f64 / size as f64)
}

/// A model's window: [`WINDOW`] for the Claude models from before the
/// million-token default — every Claude 3, Haiku 4.5, and Opus and
/// Sonnet up to 4.5 — unless the id says `[1m]`; a million for the rest,
/// and for an alias (`opus`, `sonnet`, `default`), which names a current
/// model. No model at all: [`WINDOW`], the safe side.
pub fn window(model: Option<&str>) -> u64 {
    let Some(id) = model.map(str::to_ascii_lowercase) else {
        return WINDOW;
    };
    if says_1m(&id) || !before_1m_default(&id) {
        WINDOW_1M
    } else {
        WINDOW
    }
}

/// Whether model `id` asks for the million-token window: `opus[1m]`.
fn says_1m(id: &str) -> bool {
    id.to_ascii_lowercase().contains("[1m]")
}

/// Whether model `id` (lower case) is a Claude model from before the
/// million-token default: `claude-3…`, `claude-haiku-4…`, or Opus or
/// Sonnet 4 up to 4.5 (`claude-opus-4`, `-4-1`, `-4-5`, `-4-20250514`).
fn before_1m_default(id: &str) -> bool {
    if id.contains("claude-3") || id.contains("haiku-4") {
        return true;
    }
    ["opus-4", "sonnet-4"].iter().any(|family| {
        id.match_indices(family).any(|(at, _)| {
            let rest = &id[at + family.len()..];
            let minor: String = match rest.strip_prefix('-') {
                Some(after) => after.chars().take_while(char::is_ascii_digit).collect(),
                None if rest.starts_with(|c: char| c.is_ascii_digit()) => return false,
                None => return true,
            };
            // A date (`-20250514`) is 4.0's snapshot; a minor up to 5 is 4.x.
            minor.is_empty() || minor.len() == 8 || minor.parse::<u32>().is_ok_and(|m| m <= 5)
        })
    })
}

/// The last `n` things the session said — its newest assistant messages
/// with text, each one's text blocks joined — oldest first.
pub fn last_said(tail: &str, n: usize) -> Vec<String> {
    let mut said: Vec<String> = Vec::new();
    let mut current: Option<Value> = None;
    let mut texts: Vec<String> = Vec::new();
    for line in tail.lines().rev().filter_map(own_line) {
        if line_type(&line) != Some("assistant") {
            continue;
        }
        let line_texts: Vec<String> = line
            .pointer("/message/content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        if line_texts.is_empty() {
            continue;
        }
        let id = line.pointer("/message/id").cloned().unwrap_or(Value::Null);
        if current.as_ref().is_some_and(|c| *c != id) {
            said.push(std::mem::take(&mut texts).join("\n\n"));
            if said.len() == n {
                break;
            }
        }
        current = Some(id);
        let mut line_texts = line_texts;
        line_texts.append(&mut texts);
        texts = line_texts;
    }
    if said.len() < n && !texts.is_empty() {
        said.push(texts.join("\n\n"));
    }
    said.reverse();
    said
}

/// The approved plan the PR body track posted on the pull request — the
/// newest comment headed [`PLAN_HEADING`] — when there is one.
pub fn plan_comment(detail: &PrDetail) -> Option<String> {
    detail
        .comments
        .iter()
        .rev()
        .find(|c| is_plan(&c.body))
        .map(|c| c.body.trim().to_string())
}

fn is_plan(body: &str) -> bool {
    body.trim_start()
        .trim_start_matches('#')
        .trim_start()
        .trim_start_matches("**")
        .starts_with(PLAN_HEADING)
}

/// What a fresh fixer is told about the work before it: what `from`
/// last said (`said`, oldest first) and the plan as approved. Empty with
/// neither.
pub fn handover(from: Option<&str>, why: Why, said: &[String], plan: Option<&str>) -> String {
    let mut parts = Vec::new();
    if !said.is_empty() {
        let name = from.unwrap_or("the session before you");
        let whose = match why {
            Why::AtLimit => "whose account is at its usage limit",
            _ => "whose context is nearly full",
        };
        parts.push(format!(
            "Handover: you take over this branch from the session \"{name}\", {whose}. The last things it said:"
        ));
        parts.extend(said.iter().map(|s| quote(&truncate(s, HANDOVER_CHARS))));
    }
    if let Some(plan) = plan {
        parts.push(format!(
            "The plan the owner approved for this pull request:\n\n{}",
            truncate(plan, PLAN_CHARS)
        ));
    }
    parts.join("\n\n")
}

// ---- the owner's comments ----

/// One comment the owner left on their pull request: when, where (a file
/// and line, for a review comment) and what it says, verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerComment {
    pub at: String,
    /// `` `src/a.rs` line 12 ``; None for a comment on the whole pull
    /// request.
    pub place: Option<String>,
    pub body: String,
}

/// The owner's comments on their own pull request `detail`, oldest
/// first: its conversation's comments and review bodies by its author,
/// and the review comments on its lines written as the signed-in user
/// and submitted. What orion and its agents write as that same user — the
/// approved plan, a Claude Code footer, orion's hidden blocks, Cubic
/// lines — is left out.
pub fn owner_comments(detail: &PrDetail) -> Vec<OwnerComment> {
    let mut out: Vec<OwnerComment> = detail
        .comments
        .iter()
        .filter(|c| !detail.author.is_empty() && c.author.eq_ignore_ascii_case(&detail.author))
        .filter(|c| !c.body.trim().is_empty() && !machine_written(&c.body))
        .map(|c| OwnerComment {
            at: c.at.clone(),
            place: None,
            body: c.body.trim().to_string(),
        })
        .collect();
    for thread in &detail.threads {
        for c in thread.comments.iter().filter(|c| c.mine && !c.pending) {
            if c.body.trim().is_empty() || machine_written(&c.body) {
                continue;
            }
            out.push(OwnerComment {
                at: c.at.clone(),
                place: Some(format!("`{}` {}", thread.path, thread.place())),
                body: c.body.trim().to_string(),
            });
        }
    }
    out.sort_by(|a, b| a.at.cmp(&b.at));
    out
}

/// Written by orion or an agent through the owner's `gh`, not by the
/// owner: an agent signs its comments with [`AGENT_MARKER`], and orion's
/// own blocks are hidden `<!-- orion…` comments too.
fn machine_written(body: &str) -> bool {
    is_plan(body)
        || body.contains(AGENT_MARKER)
        || body.contains("<!-- orion")
        || body.contains("Generated with [Claude Code]")
        || body.contains("Co-Authored-By: Claude")
        || body.lines().any(|l| {
            let l = l.trim_start();
            l.starts_with("Cubic dismissals:") || l.starts_with("Cubic unresolved:")
        })
}

/// The comments newer than `seen` (an RFC 3339 time), and the newest
/// time among all of them — what `seen` becomes. With `seen` None — the
/// first look at this pull request — nothing is new: what was said before
/// orion watched is history.
pub fn new_since(comments: &[OwnerComment], seen: Option<&str>) -> (Vec<OwnerComment>, String) {
    let newest = comments
        .iter()
        .map(|c| c.at.as_str())
        .chain(seen)
        .max()
        .unwrap_or_default()
        .to_string();
    let Some(seen) = seen else {
        return (Vec::new(), newest);
    };
    let new = comments
        .iter()
        .filter(|c| c.at.as_str() > seen)
        .cloned()
        .collect();
    (new, newest)
}

/// The owner's `comments` as the agent reads them: each one's place and
/// its words, verbatim.
pub fn comments_text(comments: &[OwnerComment]) -> String {
    comments
        .iter()
        .map(|c| {
            let place = match &c.place {
                Some(place) => format!("On {place}:"),
                None => "On the pull request:".to_string(),
            };
            format!("{place}\n{}", quote(&c.body))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

// ---- delivery ----

/// Work for a pull request's agent.
#[derive(Debug, Clone)]
pub enum Work {
    /// A breakage, as `land_detail` or `⌘G` diagnosed it.
    Fix(Box<AutofixForm>),
    /// Words for the agent: the owner's review comments, or a reply typed
    /// on a card — `text` already said for the agent.
    Words {
        project: ProjectId,
        pr: Box<OpenPr>,
        text: String,
        /// The approved plan, for a fresh fixer's handover.
        plan: Option<String>,
        /// What the run record says it was (`review comment`).
        reason: String,
    },
}

impl Work {
    pub fn project(&self) -> &ProjectId {
        match self {
            Work::Fix(form) => &form.project,
            Work::Words { project, .. } => project,
        }
    }

    pub fn pr(&self) -> &OpenPr {
        match self {
            Work::Fix(form) => &form.pr,
            Work::Words { pr, .. } => pr,
        }
    }

    pub fn is_fix(&self) -> bool {
        matches!(self, Work::Fix(_))
    }
}

/// Work waiting for a busy agent to be idle — or, with no agent, for the
/// fresh fixer launched for its pull request to show.
#[derive(Debug, Clone)]
pub struct Queued {
    pub agent: Option<AgentId>,
    pub work: Work,
}

/// Send `work` where [`route`] says.
pub fn deliver(app: &mut App, work: Work, out: &mut Vec<ClientRequest>) {
    deliver_with(app, work, &mut None, out);
}

/// [`deliver`], with the config a fresh fixer is launched under loaded
/// into `cfg` at most once for every delivery that shares it.
fn deliver_with(
    app: &mut App,
    work: Work,
    cfg: &mut Option<crate::config::Config>,
    out: &mut Vec<ClientRequest>,
) {
    let (project, pr) = (work.project().clone(), work.pr().clone());
    let mut to = route(app, &project, &pr.head, pr.number, &pr.url);
    if let Route::Measure(agent) = &to {
        // Inline in the unit tests: routed again at once.
        measure(app, agent);
        to = route(app, &project, &pr.head, pr.number, &pr.url);
    }
    match to {
        // A breakage never goes to a second fixer: the live one is on it,
        // and the PR is looked at again once it is done.
        Route::FixerLive(_) if work.is_fix() => {
            app.flash = Some(Flash::note(format!(
                "{} is already on #{}",
                super::agent_name(pr.number),
                pr.number
            )));
            app.dirty = true;
        }
        Route::FixerLive(id) | Route::Queue(id) => {
            let note = format!(
                "PR fixer: #{} waits for {} to finish its turn",
                pr.number,
                agent_label(app, &id)
            );
            queue(app, Some(id), work, Some(note));
        }
        // Measured on the blocking pool: delivered on the beat once in.
        Route::Measure(id) => queue(app, Some(id), work, None),
        Route::Launching => {
            let note = format!(
                "PR fixer: #{} waits for {} to start",
                pr.number,
                super::agent_name(pr.number)
            );
            queue(app, None, work, Some(note));
        }
        Route::Turn(id) => {
            let text = match visited_checkout(app, &id, &project, &pr.head) {
                Some(path) => format!(
                    "This is pull request #{n}'s branch `{head}`, checked out at `{path}`, not this session's own checkout: work and commit there (`cd {path}` first in each command, or `git -C {path}`).\n\n{turn}",
                    n = pr.number,
                    head = pr.head,
                    path = path.display(),
                    turn = turn_text(&work),
                ),
                None => turn_text(&work),
            };
            if crate::event_loop::send_turn(app, &id, text, false, out) {
                let name = agent_label(app, &id);
                sent(app, &work, &name, None);
            }
        }
        Route::Fresh { from, why } => {
            let said = from
                .as_ref()
                .and_then(|id| cached(app, id))
                .map(|c| c.said.clone())
                .unwrap_or_default();
            let from_name = from.as_ref().map(|id| agent_label(app, id));
            let plan = match &work {
                Work::Fix(form) => form.plan.clone(),
                Work::Words { plan, .. } => plan.clone(),
            };
            let handover = handover(from_name.as_deref(), why, &said, plan.as_deref());
            let before = autofix_ids(app, &project, &pr.head, pr.number);
            let cfg = cfg.get_or_insert_with(crate::config::Config::load);
            if super::launch_fresh(app, &work, &handover, cfg, out) {
                app.autofix.launches.insert(
                    pr.url.clone(),
                    Launch {
                        at: Instant::now(),
                        project,
                        branch: pr.head.clone(),
                        number: pr.number,
                        before,
                    },
                );
                let why = why.says(from_name.as_deref().unwrap_or_default());
                tracing::info!("PR fixer: a new fixer on {}: {why}", pr.url);
                sent(app, &work, &super::agent_name(pr.number), Some(&why));
            }
        }
    }
}

/// Hold `work` for `agent` (None: the fresh fixer on its way), saying
/// `note`: the newest breakage replaces an older one for the same pull
/// request, and words for it join the words already held.
fn queue(app: &mut App, agent: Option<AgentId>, work: Work, note: Option<String>) {
    let pr = work.pr().clone();
    match work {
        Work::Fix(form) => {
            // Handled for now — the open list doesn't watch it again
            // unless it breaks differently — and counted once delivered.
            app.autofix.record(&pr.url).handled = Some(form.fingerprint());
            app.autofix.forget(&pr.url);
            app.autofix
                .queued
                .retain(|q| !(q.work.is_fix() && q.work.pr().url == pr.url));
            app.autofix.queued.push(Queued {
                agent: agent.clone(),
                work: Work::Fix(form),
            });
        }
        Work::Words { text, .. } if app.autofix.queued.iter().any(|q| is_words_for(q, &pr.url)) => {
            for q in app
                .autofix
                .queued
                .iter_mut()
                .filter(|q| is_words_for(q, &pr.url))
            {
                if let Work::Words { text: held, .. } = &mut q.work {
                    held.push_str("\n\n");
                    held.push_str(&text);
                }
                q.agent = agent.clone();
            }
        }
        words => app.autofix.queued.push(Queued {
            agent: agent.clone(),
            work: words,
        }),
    }
    if let Some(note) = note {
        app.flash = Some(Flash::note(note));
    }
    app.dirty = true;
}

fn is_words_for(q: &Queued, url: &str) -> bool {
    !q.work.is_fix() && q.work.pr().url == url
}

/// The beat: each queued piece of work whose agent is idle now — or gone —
/// and measured, routed again; work held for a fresh fixer goes to it
/// once it shows, to wait for its turn to end. A breakage whose pull
/// request has moved on to another head since (the busy agent pushed) is
/// dropped: the open list watches the new head if it breaks too.
pub fn deliver_queued(app: &mut App, out: &mut Vec<ClientRequest>) {
    let landed: Vec<String> = app
        .autofix
        .launches
        .iter()
        .filter(|(_, l)| l.at.elapsed() >= LAUNCH_WAIT || launched(app, l))
        .map(|(url, _)| url.clone())
        .collect();
    for url in landed {
        app.autofix.launches.remove(&url);
    }
    app.autofix
        .context
        .retain(|_, c| c.at.elapsed() < CONTEXT_TTL);
    let mut cfg = None;
    for q in std::mem::take(&mut app.autofix.queued) {
        if let Work::Fix(form) = &q.work {
            let head = app.prs.status_or_open(&form.pr.url).head_sha;
            if !head.is_empty() && !form.refs.head_sha.is_empty() && head != form.refs.head_sha {
                continue;
            }
        }
        let Some(agent) = &q.agent else {
            let pr = q.work.pr();
            if launch_pending(app, &pr.url) {
                app.autofix.queued.push(q);
            } else if let Some(fixer) = super::fixer(app, q.work.project(), &pr.head, pr.number) {
                let agent = Some(fixer.id.clone());
                app.autofix.queued.push(Queued { agent, ..q });
            } else {
                deliver_with(app, q.work, &mut cfg, out);
            }
            continue;
        };
        let measuring = app
            .autofix
            .measuring
            .get(agent)
            .is_some_and(|at| at.elapsed() < MEASURE_TIMEOUT);
        let waiting = measuring
            || app
                .tree
                .agents
                .iter()
                .any(|a| &a.id == agent && !a.archived && busy(a));
        if waiting {
            app.autofix.queued.push(q);
        } else {
            deliver_with(app, q.work, &mut cfg, out);
        }
    }
}

/// Where `agent` works on `branch` when that checkout isn't its own: the
/// one it wrote in lately ([`super::visiting`]). None for a session whose
/// own checkout is on the branch.
fn visited_checkout(
    app: &App,
    agent: &AgentId,
    project: &ProjectId,
    branch: &str,
) -> Option<std::path::PathBuf> {
    let row = app.tree.agents.iter().find(|a| &a.id == agent)?;
    if super::on_branch(app, row, project, branch) {
        return None;
    }
    super::visiting(app, row, project, branch).map(|w| w.path.clone())
}

/// What the ledger, the flash and the run record keep of work sent to
/// `to` (`fresh`: a new `autofix-<n>`, and why).
fn sent(app: &mut App, work: &Work, to: &str, fresh: Option<&str>) {
    let new = fresh.map_or_else(String::new, |why| format!(" · new fixer: {why}"));
    let pr = work.pr().clone();
    let reason = match work {
        Work::Fix(form) => {
            let record = app.autofix.record(&pr.url);
            record.handled = Some(form.fingerprint());
            record.attempts = record.attempts.saturating_add(1);
            app.autofix.forget(&pr.url);
            let what: Vec<String> = Issue::ALL
                .into_iter()
                .filter(|i| form.picks[i.index()])
                .map(|i| match i {
                    Issue::Conflicts => "conflict".to_string(),
                    Issue::Checks => format!(
                        "ci: {}",
                        form.diagnosis
                            .failing
                            .iter()
                            .map(|c| c.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                })
                .collect();
            app.flash = Some(Flash::working(format!(
                "{to} on #{}: {}{new}",
                pr.number,
                form.diagnosis.summary()
            )));
            what.join("; ")
        }
        Work::Words { reason, .. } => {
            app.flash = Some(Flash::working(format!(
                "{to} on #{}: {reason}{new}",
                pr.number
            )));
            reason.clone()
        }
    };
    app.dirty = true;
    let Some(identifier) = super::factory_ticket(app, work.project(), &pr.head) else {
        return;
    };
    let send = crate::factory::runs::FixerSend {
        at_ms: orion_core::clock::now_ms(),
        reason,
        to: to.to_string(),
        fresh: fresh.is_some(),
    };
    crate::factory::runs::update(&identifier, |r| r.fixer_sends.push(send));
}

/// What a turn tells an agent it lands on mid-work: an idle agent may
/// still be partway through something for the pull request — changes not
/// committed yet, or a question to the owner not answered — and a fix
/// pushed on its own can turn the pull request green and see it merged
/// without that work. So the work in hand comes first, and the fix goes
/// up with it.
pub const IN_PROGRESS_RULE: &str = "If this reaches you partway through other work for this pull request (changes you haven't committed yet, or a question to the owner they haven't answered), that work comes first. Don't commit around it, and don't push this on its own: once its checks pass, the pull request can be merged without that work. Make the fix (commit it locally if you must), but push nothing yet. End by saying in one line that the fix is ready and waits for that work, then ask your open question again so it isn't lost. Once the owner answers, finish that work and push it together with the fix. With nothing else in progress, carry on as above.";

/// `work` as a new turn for the branch's own agent, ending on
/// [`IN_PROGRESS_RULE`] and [`MARKER_RULE`].
pub fn turn_text(work: &Work) -> String {
    let body = match work {
        Work::Fix(form) => format!(
            "orion's PR fixer: pull request #{n} needs fixing. Fix only what is listed under \"Fix\" below, on this branch: no new pull request, no force-push, nothing unrelated.\n\n{task}\n\nRead each failing check's logs with `gh run view <run-id> --log-failed`; no local e2e unless the logs aren't enough. Then commit with the repo's commit skill, push, then stop: orion watches CI.",
            n = form.pr.number,
            task = super::task_of(form),
        ),
        Work::Words { text, .. } => text.clone(),
    };
    format!("{body}\n\n{IN_PROGRESS_RULE}\n\n{MARKER_RULE}")
}

/// The owner's new review comments on `pr`, as the agent reads them.
pub fn comments_turn(pr: &OpenPr, comments: &[OwnerComment]) -> String {
    format!(
        "The owner commented on your pull request #{n} ({url}). Do what each comment asks, in this pull request on `{head}`: commit with the repo's commit skill, push, then stop: orion watches CI. Answer on the pull request only where a comment asks a question.\n\n{body}",
        n = pr.number,
        url = pr.url,
        head = pr.head,
        body = comments_text(comments),
    )
}

/// The most of each Cubic finding put in a turn.
const FINDING_CHARS: usize = 3_000;

/// Cubic's new `findings` on `pr`, as the branch's agent reads them —
/// round `round` of `rounds`: judge each against what it knows of the
/// change, fix what is right as a new commit on top (so Cubic reviews
/// the fix), and say why on the thread of each one it leaves.
pub fn cubic_turn(pr: &OpenPr, findings: &[&ReviewThread], round: u8, rounds: u8) -> String {
    let list = findings
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let body = t.comments.first().map_or("", |c| c.body.trim());
            let severity = crate::pr_body::cubic::severity(body)
                .map_or_else(|| "No severity".to_string(), |p| format!("P{p}"));
            let outdated = match t.outdated {
                true => " (outdated: the code under it has changed since)",
                false => "",
            };
            format!(
                "{}. {severity} on `{}` {}{outdated} — thread `{}`:\n{}",
                i + 1,
                t.path,
                t.place(),
                t.id,
                quote(&truncate(body, FINDING_CHARS)),
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let last = match round >= rounds {
        true => {
            " This is the last round orion sends: whatever Cubic finds after it goes to the owner."
        }
        false => "",
    };
    format!(
        "Cubic, the review bot, left {count} on your pull request #{n} ({url}): round {round} of {rounds}.{last} You know why this change is the way it is, so judge each finding against that before touching anything:\n\n\
         - Fix a finding that is right. A P0 or P1 is fixed unless it is wrong; a P2 or P3 when it is right and in scope.\n\
         - Leave a finding that is wrong, or that asks for something you or the owner left out on purpose (look back over this conversation and the pull request's comments for that): never redo what was decided against. Reply on its thread saying why, and list it in a comment on the pull request as `Cubic dismissals: P<n> in <file>: <why>`.\n\n\
         Make the fixes in this pull request on `{head}` as a new commit on top (no amend, no force-push) with the repo's commit skill, and push: Cubic reviews the new commit, and orion sends you whatever it finds next. Then resolve the thread of each finding you fixed. When nothing needed fixing, push nothing. Then stop.\n\n\
         Reply on a thread:\n\
         gh api graphql -f query='mutation($id: ID!, $body: String!) {{ addPullRequestReviewThreadReply(input: {{pullRequestReviewThreadId: $id, body: $body}}) {{ comment {{ id }} }} }}' -f id=<thread> -f body=<why>\n\
         Resolve one:\n\
         gh api graphql -f query='mutation($id: ID!) {{ resolveReviewThread(input: {{threadId: $id}}) {{ thread {{ isResolved }} }} }}' -f id=<thread>\n\n\
         {list}",
        count = crate::flash::plural(findings.len(), "finding"),
        n = pr.number,
        url = pr.url,
        head = pr.head,
    )
}

/// The name a session goes by, for the flash and the record.
fn agent_label(app: &App, id: &AgentId) -> String {
    app.tree
        .agents
        .iter()
        .find(|a| &a.id == id)
        .map_or_else(|| "the branch's agent".to_string(), |a| a.name.clone())
}

// ---- reading a transcript ----

/// The last `bytes` of `path`, its first, cut line dropped.
fn tail(path: &Path, bytes: u64) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(bytes);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    Some(match start {
        0 => text,
        _ => text
            .split_once('\n')
            .map(|(_, rest)| rest.to_string())
            .unwrap_or_default(),
    })
}

/// A whole line of the session's own conversation, parsed: subagent
/// lines (`isSidechain`) and a cut line are None.
fn own_line(line: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(line).ok()?;
    let sidechain = value
        .get("isSidechain")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (!sidechain).then_some(value)
}

fn line_type(line: &Value) -> Option<&str> {
    line.get("type")?.as_str()
}

fn quote(text: &str) -> String {
    text.lines()
        .map(|l| format!("> {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr_review::github::{ReviewThread, Side, ThreadComment};
    use crate::pull_request::PrComment;

    fn assistant(id: &str, text: &str, used: u64) -> String {
        serde_json::json!({
            "type": "assistant",
            "message": {
                "id": id,
                "content": [{"type": "text", "text": text}],
                "usage": {
                    "input_tokens": 10,
                    "cache_read_input_tokens": used - 10 - 100,
                    "cache_creation_input_tokens": 100,
                    "output_tokens": 999
                }
            }
        })
        .to_string()
    }

    /// Context is the newest assistant usage — input, cache read and cache
    /// creation, never output — over the model's window, a million for a
    /// `[1m]` model; a subagent's line is not the session's own.
    #[test]
    fn context_is_the_last_usage_over_the_window() {
        let sidechain = serde_json::json!({
            "type": "assistant", "isSidechain": true,
            "message": {"id": "s", "usage": {"input_tokens": 190_000}}
        })
        .to_string();
        let tail = [
            assistant("a", "first", 20_000),
            assistant("b", "second", 160_000),
            sidechain,
            "{\"type\":\"user\"}".into(),
        ]
        .join("\n");
        assert_eq!(context_in(&tail, Some("claude-sonnet-4-5")), Some(0.8));
        assert_eq!(context_in(&tail, Some("claude-sonnet-4-5[1m]")), Some(0.16));
        assert_eq!(context_in(&tail, Some("opus[1m]")), Some(0.16));
        assert_eq!(context_in(&tail, None), Some(0.8));
        assert_eq!(context_in("{\"type\":\"user\"}", None), None);
    }

    /// The model that answered decides the window, over the session's
    /// alias: an `opus` session served by Opus 5.5 at 191k tokens has a
    /// fifth of its million used, not 96% of 200k. Usage past 200k means
    /// a million, whatever the ids say.
    #[test]
    fn the_answering_model_sets_the_window() {
        let served = |model: &str, used: u64| {
            serde_json::json!({
                "type": "assistant",
                "message": {"id": "a", "model": model, "usage": {"input_tokens": used}}
            })
            .to_string()
        };
        let at = |tail: String, model: Option<&str>| {
            context_in(&tail, model).map(|used| (used * 100.0).round() / 100.0)
        };
        assert_eq!(
            at(served("claude-opus-5-5", 191_000), Some("opus")),
            Some(0.19)
        );
        assert_eq!(
            at(served("claude-haiku-4-5-20251001", 150_000), Some("haiku")),
            Some(0.75)
        );
        assert_eq!(at(served("claude-sonnet-4-5", 700_000), None), Some(0.7));
    }

    #[test]
    fn only_the_models_before_the_million_default_have_200k() {
        for id in [
            "claude-3-7-sonnet-20250219",
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            "claude-sonnet-4-20250514",
            "claude-sonnet-4-5",
            "claude-opus-4-1",
            "claude-opus-4-5-20251101",
            "claude-opus-4",
        ] {
            assert_eq!(window(Some(id)), WINDOW, "{id}");
        }
        for id in [
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-opus-4-6",
            "claude-opus-4-8",
            "claude-sonnet-4-6",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "claude-opus-4-5[1M]",
            "opus",
            "sonnet",
            "default",
        ] {
            assert_eq!(window(Some(id)), WINDOW_1M, "{id}");
        }
        assert_eq!(window(None), WINDOW);
    }

    /// The last two things said are whole messages — a message's text
    /// lines joined, tool calls between them skipped — oldest first.
    #[test]
    fn the_handover_quotes_the_last_two_messages_and_the_plan() {
        let tool = serde_json::json!({
            "type": "assistant",
            "message": {"id": "c", "content": [{"type": "tool_use", "name": "Bash"}]}
        })
        .to_string();
        let tail = [
            assistant("a", "one", 1_000),
            assistant("b", "two", 1_000),
            assistant("c", "three", 1_000),
            tool,
            assistant("c", "three more", 1_000),
        ]
        .join("\n");
        assert_eq!(last_said(&tail, 2), ["two", "three\n\nthree more"]);
        let text = handover(
            Some("RIPLO-1"),
            Why::Full(90),
            &last_said(&tail, 2),
            Some("## Plan as approved\n1. Do it"),
        );
        assert!(text.contains("\"RIPLO-1\""), "{text}");
        assert!(text.contains("> two\n\n> three"), "{text}");
        assert!(text.contains("1. Do it"), "{text}");
        assert_eq!(handover(None, Why::NoAgent, &[], None), "");
        // A long message is clipped to its cap, the `…` included.
        let long = "x".repeat(HANDOVER_CHARS + 10);
        let text = handover(None, Why::NoAgent, &[long], None);
        let quoted = text.lines().last().unwrap().trim_start_matches("> ");
        assert_eq!(quoted.chars().count(), HANDOVER_CHARS);
        assert!(quoted.ends_with('…'));
    }

    fn comment(author: &str, at: &str, body: &str) -> PrComment {
        PrComment {
            author: author.into(),
            at: at.into(),
            review_state: String::new(),
            body: body.into(),
        }
    }

    fn page() -> PrDetail {
        PrDetail {
            author: "owner".into(),
            comments: vec![
                comment("owner", "2026-11-14T10:00:00Z", "## Plan as approved\n1. x"),
                comment("owner", "2026-11-14T11:00:00Z", "Rename the flag please"),
                comment("cubic-dev-ai", "2026-11-14T11:30:00Z", "P1: unsafe"),
                comment(
                    "owner",
                    "2026-11-14T11:40:00Z",
                    "Done.\n\n🤖 Generated with [Claude Code](https://claude.com)",
                ),
            ],
            threads: vec![ReviewThread {
                id: "t".into(),
                path: "src/a.rs".into(),
                line: Some(12),
                start_line: None,
                original_line: None,
                side: Side::Right,
                resolved: false,
                outdated: false,
                comments: vec![
                    ThreadComment {
                        id: "c1".into(),
                        author: "owner".into(),
                        body: "Use the registry here".into(),
                        at: "2026-11-14T12:00:00Z".into(),
                        mine: true,
                        pending: false,
                    },
                    ThreadComment {
                        id: "c2".into(),
                        author: "owner".into(),
                        body: "not sent yet".into(),
                        at: "2026-11-14T12:05:00Z".into(),
                        mine: true,
                        pending: true,
                    },
                ],
            }],
            ..PrDetail::default()
        }
    }

    /// Only what the owner wrote, submitted: the plan orion posted, an
    /// agent's footer-signed comment, Cubic and an unsent review comment
    /// are left out; a review comment keeps its file and line.
    #[test]
    fn the_owners_comments_are_the_owners_alone() {
        let found = owner_comments(&page());
        let bodies: Vec<&str> = found.iter().map(|c| c.body.as_str()).collect();
        assert_eq!(bodies, ["Rename the flag please", "Use the registry here"]);
        assert_eq!(found[1].place.as_deref(), Some("`src/a.rs` line 12"));
        let text = comments_text(&found);
        assert!(
            text.contains("On `src/a.rs` line 12:\n> Use the registry here"),
            "{text}"
        );
        assert!(text.contains("On the pull request:\n> Rename the flag please"));
        assert_eq!(
            plan_comment(&page()).as_deref(),
            Some("## Plan as approved\n1. x")
        );
    }

    /// What an agent posted through the owner's `gh`, signed with the
    /// marker every orion prompt asks for, is not the owner's; and every
    /// turn the router sends asks for it.
    #[test]
    fn an_agents_signed_comment_is_not_the_owners() {
        let mut detail = page();
        detail.comments.push(comment(
            "owner",
            "2026-11-14T13:00:00Z",
            &format!("Renamed it, as asked.\n\n{AGENT_MARKER}"),
        ));
        let bodies: Vec<String> = owner_comments(&detail)
            .into_iter()
            .map(|c| c.body)
            .collect();
        assert_eq!(bodies, ["Rename the flag please", "Use the registry here"]);
        assert!(MARKER_RULE.contains(AGENT_MARKER));
        assert!(super::super::PRESET_TEXT.contains(AGENT_MARKER));
        let fix = crate::automations::pr_fixer::sample_form();
        let words = Work::Words {
            project: ProjectId("p".into()),
            pr: Box::new(fix.pr.clone()),
            text: "Do it".into(),
            plan: None,
            reason: String::new(),
        };
        for text in [turn_text(&words), turn_text(&Work::Fix(Box::new(fix)))] {
            assert!(text.ends_with(MARKER_RULE), "{text}");
            assert!(text.contains(IN_PROGRESS_RULE), "{text}");
        }
    }

    /// The first look baselines — nothing said before is relayed — and
    /// after it only what is newer, once.
    #[test]
    fn comments_are_relayed_once_and_history_never() {
        let all = owner_comments(&page());
        let (new, seen) = new_since(&all, None);
        assert!(new.is_empty(), "history");
        assert_eq!(seen, "2026-11-14T12:00:00Z");
        let (new, again) = new_since(&all, Some("2026-11-14T11:00:00Z"));
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].body, "Use the registry here");
        assert_eq!(again, seen);
        let (new, _) = new_since(&all, Some(&seen));
        assert!(new.is_empty(), "relayed once");
    }

    /// A session's transcript tail drops the line the cut fell in.
    #[test]
    fn the_tail_drops_its_cut_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, "first line\nsecond\nthird\n").unwrap();
        assert_eq!(tail(&path, 100).unwrap(), "first line\nsecond\nthird\n");
        assert_eq!(tail(&path, 10).unwrap(), "third\n");
    }
}
