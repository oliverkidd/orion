//! CHECK-IN AGENT: one Claude session you talk to from the Orion Slack DM,
//! usually on your phone. It sees and steers every other session, on every
//! Claude account, through the `orion` verbs (`orion sessions`, `last`,
//! `tell`, `answer`, `spawn`, `accounts`, `continue`); it never edits code
//! itself.
//!
//! - **Asked, it answers.** With Slack connected, every plain DM becomes
//!   its next turn (`waiting` alone still re-sends what waits); `⏳ On it…` goes up in the DM's thread at
//!   once and is replaced by its reply when the turn ends. It never posts
//!   unasked.
//! - **One turn at a time.** A DM that comes while it works waits in a
//!   queue ([`State::queue`]), so nothing is typed into a CLI mid-turn —
//!   or into a dialog it has open.
//! - **Replies in a thread.** A typed reply in the thread of a phone
//!   message about session X goes to it too, with X named, and X's next
//!   reply is posted back into that thread ([`Follow`]) — a conversation
//!   with X, through the check-in agent.
//! - **Its own waits** (a permission prompt, a question) go to the phone
//!   whether or not you are away: you are talking to it.
//! - **At a usage limit it moves itself** to the next Claude account not
//!   known to be at its own, and asks the cut-off turn again there
//!   ([`Daemon::checkin_move_off_limit`]) — the one session orion moves
//!   between accounts unasked.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use orion_core::harness::HarnessDescriptor;
use orion_core::{Agent, AgentId, AgentStatus, EntityId};
use serde_json::Value;

use crate::phone::{mrkdwn, section, slack, split};
use crate::registry::{CreateAgentSpec, Daemon};
use crate::slack::Session;

/// What the check-in agent is told, on its system prompt.
pub const CHECKIN_PROMPT: &str = "[orion] You are the user's check-in agent for orion, reached \
from their Slack DM to the Orion bot, usually on their phone. Each message is from them, and your \
final reply is posted back to that DM thread: keep it short, lead with the answer, use plain \
Markdown with no tables or headings. Reply only to what they ask.\n\nYou see and steer every \
agent session in orion, on every Claude account, with these commands:\n\
- orion sessions [--project p] [--account a] [--all]   what is working, done, waiting on the user or crashed\n\
- orion last <session>                         what a session last said and what it waits on\n\
- orion tell <session> <text>                  give a session its next instruction\n\
- orion answer <session> --approve | --option N | --text \"…\" | --steer \"…\"   answer what it waits on\n\
- orion spawn [--preset <name>] [--account a] [--project p] [--worktree <branch>] <task>   start a new session\n\
- orion spawn --presets                        the presets to start work with (Bug fixer, Feature builder, …)\n\
- orion accounts                               the Claude accounts and what runs on each\n\
- orion continue <session> --on <account> [--then <text>]   move a session, conversation and \
all, to another account (one out of usage, say); --then is what it carries on with\n\
Sessions are named by id prefix or name. Always pass --project (and --worktree for new work) to \
orion spawn: you run in one project's main checkout, and new work belongs in its own worktree. \
Sessions you start or steer reach the user by themselves when they need them; you don't follow up.\
\n\nA message starting \"[orion] The user replied in the Slack thread about session …\" is their \
reply to that session's message. When it just answers what the session asked, pass it through \
unchanged with orion answer (an option number, --approve, or --text with their exact words). \
Otherwise do what they asked about that session — move it to another account, tell it \
something, say what it is doing — and reply in one line with what you did; the session's own \
next reply appears in the thread by itself.\n\nYou can also read code and run read-only git and \
gh commands to answer questions. Do not edit files, commit, push, merge, archive or delete \
anything yourself: start or tell a session to. Before approving a plan, answering for the user \
or moving a session, make sure they asked for exactly that.";

/// The tools the check-in agent runs without a permission prompt: its
/// verbs and read-only looks. Anything else asks, and the ask reaches the
/// phone.
pub const ALLOWED_TOOLS: &[&str] = &[
    "Bash(orion sessions:*)",
    "Bash(orion last:*)",
    "Bash(orion tell:*)",
    "Bash(orion answer:*)",
    "Bash(orion spawn:*)",
    "Bash(orion accounts:*)",
    "Bash(orion continue:*)",
    "Bash(git log:*)",
    "Bash(git status:*)",
    "Bash(git diff:*)",
    "Bash(git show:*)",
    "Bash(gh pr view:*)",
    "Bash(gh pr list:*)",
    "Bash(gh pr checks:*)",
    "Read",
    "Grep",
    "Glob",
];

/// The check-in agent's row name.
pub const NAME: &str = "check-in";

const ON_IT: &str = "⏳ On it…";
const QUEUED: &str = "⏳ Queued behind your last message…";
const STARTED_FRESH: &str = "Started fresh: the next message starts a new check-in agent.";
const NO_CHECKIN_AGENT: &str = "There is no check-in agent running; the next message starts one.";
const EMPTY_REPLY: &str = "Done.";
const DROPPED: &str = "✗ Dropped: you started the check-in agent fresh.";
/// How long a [`Follow`] waits for its session to start working.
const FOLLOW_FOR: Duration = Duration::from_secs(2 * 60 * 60);
/// How long a followed session that started working may take to reply
/// before the follow is dropped all the same.
const FOLLOW_RAN_FOR: Duration = Duration::from_secs(24 * 60 * 60);
/// How long an account the check-in agent stopped on counts as limited.
const LIMITED_FOR: Duration = Duration::from_secs(5 * 60 * 60);
/// How often a turn held because every account is at its limit is tried
/// again.
const RETRY_EVERY: Duration = Duration::from_secs(30 * 60);

/// The words that start a fresh check-in agent.
const RESET_WORDS: [&str; 3] = ["new", "reset", "start over"];

/// One message for the check-in agent: what it is told, the thread its
/// reply goes in, and the placeholder that reply replaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub text: String,
    pub thread: String,
    pub placeholder: Option<String>,
}

/// A session whose next reply goes into a Slack thread: you replied to
/// its message there in words.
#[derive(Debug, Clone)]
struct Follow {
    thread: String,
    armed_at: Instant,
    /// It has started working since: its next stop is the reply.
    ran: bool,
}

#[derive(Default)]
struct State {
    /// The turn it is on, whose reply the next `Finished` posts.
    current: Option<Turn>,
    queue: VecDeque<Turn>,
    follows: HashMap<AgentId, Follow>,
    /// Accounts the check-in agent stopped on, and when.
    limited: HashMap<String, Instant>,
    /// Accounts tried for the current turn: one move to each, no loops.
    tried: HashSet<String>,
    /// Every account is at its limit: said once, then tried again on the
    /// next message or every [`RETRY_EVERY`].
    all_limited: bool,
    retry_armed: bool,
}

/// The check-in agent's state, on the daemon.
#[derive(Default)]
pub struct CheckIn {
    state: Mutex<State>,
}

/// What a plain DM to the bot asks of the check-in agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// Its next turn.
    Turn(String),
    /// Archive it; the next message starts a fresh one.
    Reset,
    /// Move it to this account by hand.
    Use(String),
}

/// What DM `words` (already addressed to it) asks.
pub fn ask_of(words: &str) -> Ask {
    let trimmed = words.trim();
    let lower = trimmed.to_ascii_lowercase();
    if RESET_WORDS.contains(&lower.trim_end_matches(['.', '!']).trim()) {
        return Ask::Reset;
    }
    if let Some(rest) = lower.strip_prefix("use ") {
        let account = rest.trim();
        if !account.is_empty() && !account.contains(' ') {
            return Ask::Use(trimmed[4..].trim().to_string());
        }
    }
    Ask::Turn(trimmed.to_string())
}

/// The turn a typed thread reply about `agent` makes: the session named,
/// with where it stands, then the reply word for word.
pub fn thread_turn(agent: &Agent, account: &str, waits: Option<&str>, words: &str) -> String {
    let short: String = agent.id.as_str().chars().take(8).collect();
    let waiting = waits.unwrap_or("nothing");
    format!(
        "[orion] The user replied in the Slack thread about session {} ({short}, {account}, {}, \
         waiting on: {waiting}). Their reply: {words}",
        agent.name,
        agent.status_word()
    )
}

/// The Claude accounts in the order the check-in agent tries them: the
/// one with the fewest sessions at work on it first, to spread the load
/// (`agents`, the check-in agent's own left out), the default account
/// first among equals, then as Settings lists them. Only accounts that
/// can take a Claude session; which are at their limit is
/// [`next_account`]'s to skip.
pub fn account_order(all: &[HarnessDescriptor], agents: &[Agent]) -> Vec<HarnessDescriptor> {
    let busy = |id: &str| {
        agents
            .iter()
            .filter(|a| {
                !a.archived
                    && !orion_core::automation::is_checkin(a.automation.as_deref())
                    && matches!(a.status, AgentStatus::Running | AgentStatus::NeedsFeedback)
                    && account_of(a) == id
            })
            .count()
    };
    let mut usable: Vec<(usize, bool, usize, &HarnessDescriptor)> = all
        .iter()
        .filter(|entry| entry.enabled && entry.takes_claude_sessions())
        .enumerate()
        .map(|(at, e)| {
            (
                busy(&e.id),
                e.id != orion_core::AgentKind::Claude.as_str(),
                at,
                e,
            )
        })
        .collect();
    usable.sort_by_key(|(busy, not_default, at, _)| (*busy, *not_default, *at));
    usable.into_iter().map(|(.., e)| e.clone()).collect()
}

/// The account `agent` runs on, as a registry id.
pub fn account_of(agent: &Agent) -> String {
    orion_core::harness::registry_id(agent.kind, agent.custom_harness.as_deref()).to_string()
}

/// The next account to move to from a limit: the first in `order` not
/// tried for this turn, not remembered as limited within
/// [`LIMITED_FOR`], and with no session on it stopped on a limit now.
fn next_account(
    order: &[HarnessDescriptor],
    tried: &HashSet<String>,
    limited: &HashMap<String, Instant>,
    limited_now: &HashSet<String>,
    now: Instant,
) -> Option<HarnessDescriptor> {
    order
        .iter()
        .find(|entry| {
            !tried.contains(&entry.id)
                && !limited_now.contains(&entry.id)
                && limited
                    .get(&entry.id)
                    .is_none_or(|at| now.duration_since(*at) >= LIMITED_FOR)
        })
        .cloned()
}

/// The accounts with a live session stopped on a usage limit now.
fn accounts_at_limit(agents: &[Agent]) -> HashSet<String> {
    agents
        .iter()
        .filter(|a| a.limit_reached().is_some())
        .map(account_of)
        .collect()
}

/// The project the check-in agent runs in: the one you worked in last —
/// the project of the session whose status moved most recently — else
/// the first. It sees and steers every project from there.
fn pick_project<'a>(
    projects: &'a [orion_core::Project],
    worktrees: &[orion_core::Worktree],
    agents: &[Agent],
) -> Option<&'a orion_core::Project> {
    let latest = agents
        .iter()
        .filter(|a| !a.archived && !orion_core::automation::is_checkin(a.automation.as_deref()))
        .filter_map(|a| {
            let worktree = worktrees.iter().find(|w| w.id == a.worktree_id)?;
            Some((a.status_changed_at, &worktree.project_id))
        })
        .max_by_key(|(at, _)| *at)
        .and_then(|(_, id)| projects.iter().find(|p| &p.id == id));
    latest.or_else(|| projects.iter().min_by_key(|p| p.sort_order))
}

/// The words of DM `text` for the check-in agent: all of it, an
/// `@orion` / `orion,` / `orion:` it starts with taken off. None when
/// nothing is left.
pub(crate) fn addressed(text: &str) -> Option<String> {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    let rest = ["@orion", "orion,", "orion:"]
        .iter()
        .find(|prefix| lower.starts_with(**prefix))
        .map_or(text, |prefix| {
            text[prefix.len()..].trim_start_matches([',', ':']).trim()
        });
    (!rest.is_empty()).then(|| rest.to_string())
}

/// Run `f` off the async workers, a panic read as its error.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
}

impl Daemon {
    /// Whether the CHECK-IN AGENT takes typed DMs: with Slack connected,
    /// whenever it has a project to live in and a Claude account to run
    /// on — but never under [`orion_core::env::NO_CHECKIN`]. Otherwise a
    /// plain DM re-sends what waits, and words in a thread answer its
    /// session, as before it.
    pub(crate) fn checkin_listening(&self) -> bool {
        if std::env::var_os(orion_core::env::NO_CHECKIN).is_some() {
            return false;
        }
        let Ok((projects, _, agents, _)) = self.store.load_tree() else {
            return false;
        };
        !projects.is_empty() && !self.checkin_accounts(&agents).is_empty()
    }

    /// The Claude accounts it may run on, in the order it tries them.
    fn checkin_accounts(&self, agents: &[Agent]) -> Vec<HarnessDescriptor> {
        account_order(&crate::registry::harness_registry(), agents)
    }

    /// The check-in agent: the unarchived session tagged `checkin`.
    pub(crate) fn checkin_agent(&self) -> Option<Agent> {
        let (_, _, agents, _) = self.store.load_tree().ok()?;
        agents
            .into_iter()
            .find(|a| !a.archived && orion_core::automation::is_checkin(a.automation.as_deref()))
    }

    /// Whether `id` is the check-in agent.
    pub(crate) fn is_checkin(&self, id: &AgentId) -> bool {
        self.store
            .get_agent(id)
            .ok()
            .flatten()
            .is_some_and(|a| orion_core::automation::is_checkin(a.automation.as_deref()))
    }

    /// Whether `id`'s next reply is followed into a Slack thread.
    pub(crate) fn checkin_follows(&self, id: &AgentId) -> bool {
        self.checkin.state.lock().unwrap().follows.contains_key(id)
    }

    /// The label an account shows, by registry id.
    fn account_label(&self, id: &str) -> String {
        crate::registry::harness_registry()
            .into_iter()
            .find(|e| e.id == id)
            .map(|e| e.display_label().to_string())
            .unwrap_or_else(|| id.to_string())
    }

    /// A plain DM addressed to the check-in agent (`words`, its own `ts`).
    pub(crate) async fn checkin_dm(
        self: &Arc<Self>,
        session: &Arc<Session>,
        words: &str,
        ts: &str,
    ) {
        let _ = self.store.insert_checkin_thread(ts, None);
        match ask_of(words) {
            Ask::Reset => {
                let said = match self.checkin_agent() {
                    Some(agent) => match self.archive_agent(&agent.id) {
                        Ok(()) => {
                            let dropped: Vec<Turn> = {
                                let mut state = self.checkin.state.lock().unwrap();
                                let follows = std::mem::take(&mut state.follows);
                                let old = std::mem::replace(
                                    &mut *state,
                                    State {
                                        follows,
                                        ..Default::default()
                                    },
                                );
                                old.current.into_iter().chain(old.queue).collect()
                            };
                            for placeholder in dropped.iter().filter_map(|t| t.placeholder.as_ref())
                            {
                                edit(session, placeholder, DROPPED.to_string()).await;
                            }
                            STARTED_FRESH.to_string()
                        }
                        Err(e) => format!("✗ Couldn't start fresh: {e:#}"),
                    },
                    None => NO_CHECKIN_AGENT.to_string(),
                };
                say_in(session, ts, said).await;
            }
            Ask::Use(account) => {
                let said = self.checkin_use(&account).await;
                say_in(session, ts, said).await;
            }
            Ask::Turn(text) => {
                let placeholder = say_in(session, ts, ON_IT.to_string()).await;
                self.checkin_enqueue(
                    session,
                    Turn {
                        text,
                        thread: ts.to_string(),
                        placeholder,
                    },
                )
                .await;
            }
        }
    }

    /// A typed reply in thread `thread`, about session `about` when the
    /// thread is a phone message's: a turn naming it, and its next reply
    /// followed into the thread.
    pub(crate) async fn checkin_thread_reply(
        self: &Arc<Self>,
        session: &Arc<Session>,
        words: &str,
        thread: &str,
        about: Option<AgentId>,
    ) {
        let about = about.and_then(|id| self.store.get_agent(&id).ok().flatten());
        let _ = self
            .store
            .insert_checkin_thread(thread, about.as_ref().map(|a| &a.id));
        let text = match &about {
            Some(agent) if !orion_core::automation::is_checkin(agent.automation.as_deref()) => {
                let waits = match agent.status {
                    AgentStatus::NeedsFeedback => match agent.limit_reached() {
                        Some(limit) => Some(limit.words()),
                        None => self.wait_reason(&agent.id).map(|r| r.describe()),
                    },
                    _ => None,
                };
                let account = self.account_label(&account_of(agent));
                self.checkin.state.lock().unwrap().follows.insert(
                    agent.id.clone(),
                    Follow {
                        thread: thread.to_string(),
                        armed_at: Instant::now(),
                        ran: false,
                    },
                );
                thread_turn(agent, &account, waits.as_deref(), words)
            }
            _ => words.to_string(),
        };
        let placeholder = say_in(session, thread, ON_IT.to_string()).await;
        self.checkin_enqueue(
            session,
            Turn {
                text,
                thread: thread.to_string(),
                placeholder,
            },
        )
        .await;
    }

    /// `turn` to the check-in agent now if it is free, else queued.
    async fn checkin_enqueue(self: &Arc<Self>, session: &Arc<Session>, turn: Turn) {
        let agent = self.checkin_agent();
        // Red over a dialog of its own: typing now would answer it.
        let red = agent
            .as_ref()
            .is_some_and(|a| a.status == AgentStatus::NeedsFeedback);
        let at_limit = agent.as_ref().is_some_and(|a| a.limit_reached().is_some());
        enum Next {
            Send,
            Move(AgentId),
            Wait,
        }
        let next = {
            let mut state = self.checkin.state.lock().unwrap();
            if state.current.is_some() {
                state.queue.push_back(turn.clone());
                Next::Wait
            } else if let (true, Some(agent)) = (at_limit, &agent) {
                // Stopped on its limit with nothing in hand: move, and
                // ask the oldest waiting message there.
                state.queue.push_back(turn.clone());
                state.current = state.queue.pop_front();
                state.all_limited = false;
                state.tried.clear();
                Next::Move(agent.id.clone())
            } else if red {
                state.queue.push_back(turn.clone());
                Next::Wait
            } else {
                state.current = Some(turn.clone());
                state.tried.clear();
                Next::Send
            }
        };
        match next {
            Next::Send => self.checkin_send(session, turn).await,
            Next::Move(id) => self.checkin_move_off_limit(session, &id).await,
            Next::Wait => {
                if let Some(placeholder) = &turn.placeholder {
                    edit(session, placeholder, QUEUED.to_string()).await;
                }
            }
        }
    }

    /// Hand `turn` (now current) to the check-in agent: typed into it, or
    /// the agent made with it as its first prompt.
    async fn checkin_send(self: &Arc<Self>, session: &Arc<Session>, turn: Turn) {
        let result = match self.checkin_agent() {
            Some(agent) => self.send_turn_off_thread(&agent.id, &turn.text).await,
            None => self.create_checkin(&turn.text).await.map(drop),
        };
        if let Err(e) = result {
            tracing::warn!(error = %e, "the check-in agent didn't take a turn");
            if let Some(placeholder) = &turn.placeholder {
                edit(session, placeholder, format!("✗ Not sent: {e:#}")).await;
            }
            self.checkin.state.lock().unwrap().current = None;
            self.checkin_next(session).await;
        }
    }

    /// A new check-in agent opening on `first`: in the main checkout of
    /// the project you worked in last, on the least busy account not
    /// known to be at its limit.
    async fn create_checkin(self: &Arc<Self>, first: &str) -> Result<EntityId> {
        let (projects, worktrees, agents, _) = self.store.load_tree()?;
        let project = pick_project(&projects, &worktrees, &agents)
            .context("no project to run the check-in agent in — add one in orion")?;
        let worktree = worktrees
            .iter()
            .find(|w| w.project_id == project.id && w.is_main)
            .context("the check-in agent's project has no main checkout")?;
        let order = self.checkin_accounts(&agents);
        let account = {
            let state = self.checkin.state.lock().unwrap();
            next_account(
                &order,
                &HashSet::new(),
                &state.limited,
                &accounts_at_limit(&agents),
                Instant::now(),
            )
            .or_else(|| order.first().cloned())
        }
        .context("no Claude account to run the check-in agent on")?;
        let (kind, custom_harness) = account.session_kind();
        tracing::info!(account = %account.id, project = %project.name, "starting the check-in agent");
        self.create_agent(CreateAgentSpec {
            worktree: worktree.id.clone(),
            name: NAME.into(),
            kind,
            custom_harness,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: Some(first.to_string()),
            pr_url: None,
            mode: Default::default(),
            automation: Some(orion_core::automation::CHECKIN.0.into()),
        })
        .await
    }

    /// The next queued turn, if it is free for one.
    async fn checkin_next(self: &Arc<Self>, session: &Arc<Session>) {
        let next = {
            let mut state = self.checkin.state.lock().unwrap();
            match state.current {
                Some(_) => None,
                None => {
                    let next = state.queue.pop_front();
                    if next.is_some() {
                        state.current = next.clone();
                        state.tried.clear();
                    }
                    next
                }
            }
        };
        if let Some(turn) = next {
            if let Some(placeholder) = &turn.placeholder {
                edit(session, placeholder, ON_IT.to_string()).await;
            }
            Box::pin(self.checkin_send(session, turn)).await;
        }
    }

    /// `use <account>`: move the check-in agent there by hand.
    async fn checkin_use(self: &Arc<Self>, account: &str) -> String {
        let Some(agent) = self.checkin_agent() else {
            return NO_CHECKIN_AGENT.into();
        };
        let all = crate::registry::harness_registry();
        let want = match account.trim().to_lowercase() {
            w if w == "default" => orion_core::AgentKind::Claude.as_str().to_string(),
            w => w,
        };
        let usable = || {
            all.iter()
                .filter(|e| e.enabled && e.takes_claude_sessions())
        };
        let labelled: Vec<_> = usable()
            .filter(|e| e.display_label().to_lowercase().contains(&want))
            .collect();
        let target = usable()
            .find(|e| e.id.to_lowercase() == want)
            .or(match labelled.as_slice() {
                [only] => Some(*only),
                _ => None,
            });
        let Some(target) = target else {
            return format!("✗ No Claude account `{account}`.");
        };
        // A booting CLI drops typed input: a turn held up (by a limit,
        // say) rides the move instead.
        let carried = {
            let mut state = self.checkin.state.lock().unwrap();
            state.limited.remove(&target.id);
            state.tried.clear();
            state.all_limited = false;
            if state.current.is_none() {
                state.current = state.queue.pop_front();
            }
            state.current.clone()
        };
        let (daemon, id, to) = (self.clone(), agent.id.clone(), target.id.clone());
        let then = carried.as_ref().map(|t| t.text.clone());
        let moved =
            blocking(move || daemon.continue_agent_on_with(&id, &to, then.as_deref())).await;
        match moved {
            Ok(()) => format!("The check-in agent is on {} now.", target.display_label()),
            Err(e) => {
                let mut state = self.checkin.state.lock().unwrap();
                if let Some(turn) = state.current.take() {
                    state.queue.push_front(turn);
                }
                format!("✗ Not moved: {e:#}")
            }
        }
    }

    /// A status change of any session: the check-in agent's own turn
    /// ending, or a followed session's reply.
    pub(crate) async fn checkin_on_status(self: &Arc<Self>, agent: &AgentId, status: AgentStatus) {
        let Some(session) = self.slack.session() else {
            return;
        };
        if self.is_checkin(agent) {
            match status {
                AgentStatus::Finished => self.checkin_finished(&session, agent).await,
                AgentStatus::NeedsFeedback => {
                    let limited = self
                        .store
                        .get_agent(agent)
                        .ok()
                        .flatten()
                        .is_some_and(|a| a.limit_reached().is_some());
                    if limited {
                        self.checkin_move_off_limit(&session, agent).await;
                    }
                }
                AgentStatus::Terminated => self.checkin_crashed(&session, agent).await,
                _ => {}
            }
            return;
        }
        self.follow_status(&session, agent, status).await;
    }

    /// Its turn is over: the reply replaces the placeholder, the rest of
    /// it below in the thread; then the next queued turn.
    async fn checkin_finished(self: &Arc<Self>, session: &Arc<Session>, id: &AgentId) {
        let Some(turn) = self.checkin.state.lock().unwrap().current.take() else {
            // A turn typed at the desk, or one a dialog held up: whatever
            // waited goes now.
            self.checkin_next(session).await;
            return;
        };
        let said = self.last_said(id).await;
        post_reply(session, &turn, &said).await;
        {
            let mut state = self.checkin.state.lock().unwrap();
            state.tried.clear();
            state.all_limited = false;
        }
        self.checkin_next(session).await;
    }

    async fn checkin_crashed(self: &Arc<Self>, session: &Arc<Session>, id: &AgentId) {
        let Some(turn) = self.checkin.state.lock().unwrap().current.take() else {
            self.checkin_next(session).await;
            return;
        };
        let said = self.last_said(id).await;
        let why = said
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("it exited")
            .to_string();
        if let Some(placeholder) = &turn.placeholder {
            edit(
                session,
                placeholder,
                format!("✗ The check-in agent stopped: {why}. Send again to restart it."),
            )
            .await;
        }
        self.checkin_next(session).await;
    }

    /// Type `text` into session `id` as its next turn, off the async workers.
    pub(crate) async fn send_turn_off_thread(
        self: &Arc<Self>,
        id: &AgentId,
        text: &str,
    ) -> Result<()> {
        let (daemon, id, text) = (self.clone(), id.clone(), text.to_string());
        blocking(move || {
            daemon.send_turn(
                &id,
                &text,
                crate::pty::DEFAULT_COLS,
                crate::pty::DEFAULT_ROWS,
            )
        })
        .await
    }

    /// What `id` last said, read off its transcript.
    async fn last_said(self: &Arc<Self>, id: &AgentId) -> String {
        let (daemon, id) = (self.clone(), id.clone());
        tokio::task::spawn_blocking(move || daemon.last_response(&id).0)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// The check-in agent stopped on its account's usage limit: move it
    /// to the next account not known to be at its own and ask the turn
    /// it was on again there. With every account at its limit, say so
    /// once and try again later.
    pub(crate) async fn checkin_move_off_limit(
        self: &Arc<Self>,
        session: &Arc<Session>,
        id: &AgentId,
    ) {
        let Ok(Some(agent)) = self.store.get_agent(id) else {
            return;
        };
        let from = account_of(&agent);
        let agents = self
            .store
            .load_tree()
            .map(|(_, _, agents, _)| agents)
            .unwrap_or_default();
        let order = self.checkin_accounts(&agents);
        let mut limited_now = accounts_at_limit(&agents);
        // Its own row is red on `from`; the others' tell about theirs.
        limited_now.remove(&from);
        loop {
            let (next, turn) = {
                let mut state = self.checkin.state.lock().unwrap();
                state.limited.insert(from.clone(), Instant::now());
                state.tried.insert(from.clone());
                let next = next_account(
                    &order,
                    &state.tried,
                    &state.limited,
                    &limited_now,
                    Instant::now(),
                );
                if let Some(next) = &next {
                    state.tried.insert(next.id.clone());
                    // Nothing asked of it now: the next queued turn rides
                    // the move, since a booting CLI drops typed input.
                    if state.current.is_none() {
                        state.current = state.queue.pop_front();
                    }
                }
                (next, state.current.clone())
            };
            let Some(next) = next else {
                self.checkin_all_limited(session, &agent, turn).await;
                return;
            };
            let then = turn.as_ref().map(|t| t.text.clone());
            let (daemon, moving, to) = (self.clone(), id.clone(), next.id.clone());
            let moved =
                blocking(move || daemon.continue_agent_on_with(&moving, &to, then.as_deref()))
                    .await;
            match moved {
                Ok(()) => {
                    tracing::info!(from = %from, to = %next.id, "the check-in agent moved off a usage limit");
                    let line = format!(
                        "⏳ {} hit its limit; moved to {}, carrying on…",
                        self.account_label(&from),
                        next.display_label()
                    );
                    if let Some(placeholder) = turn.and_then(|t| t.placeholder) {
                        edit(session, &placeholder, line).await;
                    }
                    return;
                }
                Err(e) => {
                    tracing::warn!(to = %next.id, error = %e, "the check-in agent couldn't move there");
                }
            }
        }
    }

    /// No account is left to try: put the turn back at the head of the
    /// queue, say so once, and try again in [`RETRY_EVERY`].
    async fn checkin_all_limited(
        self: &Arc<Self>,
        session: &Arc<Session>,
        agent: &Agent,
        turn: Option<Turn>,
    ) {
        let (first_time, arm) = {
            let mut state = self.checkin.state.lock().unwrap();
            if let Some(turn) = state.current.take() {
                state.queue.push_front(turn);
            }
            let first_time = !state.all_limited;
            state.all_limited = true;
            let arm = !state.retry_armed;
            state.retry_armed = true;
            (first_time, arm)
        };
        if first_time {
            let why = agent
                .usage_limit
                .as_ref()
                .and_then(|l| l.message.clone())
                .unwrap_or_else(|| "limit reached".into());
            let line = format!(
                "Every account is at its limit ({}: {why}). I'll pick your message up once one \
                 resets — or reply \"use <account>\".",
                self.account_label(&account_of(agent))
            );
            match turn.and_then(|t| t.placeholder) {
                Some(placeholder) => edit(session, &placeholder, line).await,
                None => {
                    let (api, dm) = (session.api.clone(), session.dm.clone());
                    slack("chat.postMessage", move || api.post(&dm, &line, None, None)).await;
                }
            }
        }
        if arm {
            let daemon = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(RETRY_EVERY).await;
                daemon.checkin_retry().await;
            });
            // (`checkin_retry` is boxed: it comes back round to here.)
        }
    }

    /// Try a held turn again: the memory of limited accounts forgotten,
    /// so each is tried once more — a limit still in force stops it again
    /// at once.
    fn checkin_retry(
        self: Arc<Self>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async move { self.checkin_retry_now().await })
    }

    async fn checkin_retry_now(self: &Arc<Self>) {
        let has_work = {
            let mut state = self.checkin.state.lock().unwrap();
            state.retry_armed = false;
            state.limited.clear();
            state.tried.clear();
            !state.queue.is_empty()
        };
        let (Some(session), true) = (self.slack.session(), has_work) else {
            return;
        };
        let Some(agent) = self.checkin_agent() else {
            self.checkin_next(&session).await;
            return;
        };
        if agent.limit_reached().is_none() {
            self.checkin_next(&session).await;
            return;
        }
        // Still red on a limit: another account, when there is one
        // (the move carries the held turn); else its own, which may have
        // reset.
        let here = account_of(&agent);
        let agents = self
            .store
            .load_tree()
            .map(|(_, _, agents, _)| agents)
            .unwrap_or_default();
        if self.checkin_accounts(&agents).iter().any(|e| e.id != here) {
            self.checkin_move_off_limit(&session, &agent.id).await;
            return;
        }
        let next = {
            let mut state = self.checkin.state.lock().unwrap();
            if state.current.is_none() {
                state.current = state.queue.pop_front();
                state.current.clone()
            } else {
                None
            }
        };
        if let Some(next) = next {
            self.checkin_send(&session, next).await;
        }
    }

    /// A followed session's status: its next reply after it worked goes
    /// into the thread you replied in.
    async fn follow_status(
        self: &Arc<Self>,
        session: &Arc<Session>,
        id: &AgentId,
        status: AgentStatus,
    ) {
        let follow = {
            let mut state = self.checkin.state.lock().unwrap();
            state.follows.retain(|_, f| {
                let age = f.armed_at.elapsed();
                age < FOLLOW_FOR || (f.ran && age < FOLLOW_RAN_FOR)
            });
            let Some(follow) = state.follows.get_mut(id) else {
                return;
            };
            match status {
                AgentStatus::Running => {
                    follow.ran = true;
                    return;
                }
                AgentStatus::Finished | AgentStatus::NeedsFeedback | AgentStatus::Terminated
                    if follow.ran =>
                {
                    state.follows.remove(id)
                }
                _ => return,
            }
        };
        let Some(follow) = follow else { return };
        let Ok(Some(agent)) = self.store.get_agent(id) else {
            return;
        };
        let said = self.last_said(id).await;
        let mut text = match said.trim() {
            "" => format!("*{}* is done.", agent.name),
            said => format!("*{}*:\n{}", agent.name, mrkdwn(said)),
        };
        match status {
            AgentStatus::NeedsFeedback => {
                let waits = match agent.limit_reached() {
                    Some(limit) => limit.words(),
                    None => self
                        .wait_reason(id)
                        .map(|r| r.describe())
                        .unwrap_or_else(|| "your answer".into()),
                };
                text.push_str(&format!(
                    "\n\n*It's waiting on:* {}\nReply here to answer it.",
                    crate::phone::escape(&waits)
                ));
            }
            AgentStatus::Terminated => text.push_str("\n\n*It stopped.* Reply here to restart it."),
            _ => {}
        }
        let (api, dm, thread) = (session.api.clone(), session.dm.clone(), follow.thread);
        slack("chat.postMessage", move || {
            for piece in split(&text) {
                api.post(&dm, &piece, None, Some(&thread))?;
            }
            Ok(())
        })
        .await;
    }
}

/// Post `text` in thread `thread` of the phone's DM: its `ts`.
async fn say_in(session: &Arc<Session>, thread: &str, text: String) -> Option<String> {
    let (api, dm, thread) = (session.api.clone(), session.dm.clone(), thread.to_string());
    slack("chat.postMessage", move || {
        api.post(&dm, &text, None, Some(&thread))
    })
    .await
}

/// Rewrite the bot's message `ts` in the phone's DM to say `text`.
async fn edit(session: &Arc<Session>, ts: &str, text: String) {
    let (api, dm, ts) = (session.api.clone(), session.dm.clone(), ts.to_string());
    slack("chat.update", move || {
        let blocks: Vec<Value> = vec![section(text.clone())];
        api.update(&dm, &ts, &crate::phone::clip(&text, 150), &blocks)
    })
    .await;
}

/// The check-in agent's reply to `turn`: its first section in place of
/// the placeholder, the rest below it in the thread.
async fn post_reply(session: &Arc<Session>, turn: &Turn, said: &str) {
    let text = match said.trim() {
        "" => EMPTY_REPLY.to_string(),
        said => mrkdwn(said),
    };
    let mut pieces = split(&text).into_iter();
    let first = pieces.next().unwrap_or_else(|| EMPTY_REPLY.to_string());
    let rest: Vec<String> = pieces.collect();
    match &turn.placeholder {
        Some(placeholder) => edit(session, placeholder, first).await,
        None => {
            say_in(session, &turn.thread, first).await;
        }
    }
    let (api, dm, thread) = (session.api.clone(), session.dm.clone(), turn.thread.clone());
    if !rest.is_empty() {
        slack("chat.postMessage", move || {
            for piece in &rest {
                api.post(&dm, piece, None, Some(&thread))?;
            }
            Ok(())
        })
        .await;
    }
}

/// `--allowedTools` and orion's check-in prompt for the check-in agent's
/// Claude launch: the flag pair, and the system prompt with its
/// instructions after `system`.
pub fn launch_extras(system: Option<String>) -> (Vec<String>, String) {
    let prompt = match system {
        Some(system) => format!("{system}\n\n{CHECKIN_PROMPT}"),
        None => CHECKIN_PROMPT.to_string(),
    };
    (
        vec!["--allowedTools".to_string(), ALLOWED_TOOLS.join(",")],
        prompt,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use orion_core::AgentKind;

    fn agent(id: &str, account: Option<&str>, status: AgentStatus) -> Agent {
        Agent {
            id: AgentId(id.into()),
            worktree_id: orion_core::WorktreeId("w".into()),
            name: id.into(),
            status,
            archived: false,
            archived_at: 0,
            unseen: false,
            status_changed_at: 0,
            kind: AgentKind::Claude,
            custom_harness: account.map(str::to_string),
            model: None,
            effort: None,
            session_id: Some("s".into()),
            sort_order: 0,
            alive: true,
            recent_prompts: vec![],
            usage_limit: None,
            automation: None,
        }
    }

    fn accounts() -> Vec<HarnessDescriptor> {
        let accounts = vec![
            orion_core::claude_account::ClaudeAccount {
                id: "work".into(),
                config_dir: "~/.claude-work".into(),
                name: String::new(),
                enabled: true,
            },
            orion_core::claude_account::ClaudeAccount {
                id: "personal".into(),
                config_dir: "~/.claude-personal".into(),
                name: String::new(),
                enabled: true,
            },
        ];
        orion_core::harness::registry(&Default::default(), &accounts)
    }

    #[test]
    fn a_dm_asks_for_a_turn_a_reset_or_an_account() {
        assert_eq!(
            ask_of("what's running?"),
            Ask::Turn("what's running?".into())
        );
        assert_eq!(ask_of("New"), Ask::Reset);
        assert_eq!(ask_of("start over."), Ask::Reset);
        assert_eq!(ask_of("use personal"), Ask::Use("personal".into()));
        assert_eq!(
            ask_of("use the other one please"),
            Ask::Turn("use the other one please".into())
        );
    }

    #[test]
    fn accounts_are_tried_least_busy_first_the_default_among_equals() {
        let ids = |agents: &[Agent]| -> Vec<String> {
            account_order(&accounts(), agents)
                .into_iter()
                .map(|e| e.id)
                .collect()
        };
        let idle = ids(&[]);
        assert_eq!(idle[0], "claude");
        assert!(idle.contains(&"work".to_string()) && idle.contains(&"personal".to_string()));
        assert!(!idle.contains(&"codex".to_string()), "only Claude accounts");
        let busy = ids(&[
            agent("a", None, AgentStatus::Running),
            agent("b", Some("work"), AgentStatus::Finished),
        ]);
        assert_ne!(busy[0], "claude", "the default has a session at work");
        assert_eq!(busy.last().map(String::as_str), Some("claude"));
    }

    #[test]
    fn every_dm_is_for_it_and_a_name_in_front_is_taken_off() {
        assert_eq!(
            addressed("what's running?").as_deref(),
            Some("what's running?")
        );
        assert_eq!(
            addressed("@orion what's running?").as_deref(),
            Some("what's running?")
        );
        assert_eq!(
            addressed("Orion, status please").as_deref(),
            Some("status please")
        );
        assert_eq!(addressed("@orion"), None);
        assert_eq!(addressed("   "), None);
    }

    #[test]
    fn the_next_account_skips_tried_remembered_and_limited_ones() {
        let order = account_order(&accounts(), &[]);
        let now = Instant::now();
        let mut tried = HashSet::new();
        tried.insert("claude".to_string());
        let mut limited_now = HashSet::new();
        limited_now.insert("work".to_string());
        let next = next_account(&order, &tried, &HashMap::new(), &limited_now, now).unwrap();
        assert_eq!(next.id, "personal");
        let mut limited = HashMap::new();
        limited.insert("personal".to_string(), now);
        assert!(next_account(&order, &tried, &limited, &limited_now, now).is_none());
        // Remembered long enough ago, it counts again.
        let old = now - LIMITED_FOR - Duration::from_secs(1);
        let mut limited = HashMap::new();
        limited.insert("personal".to_string(), old);
        assert_eq!(
            next_account(&order, &tried, &limited, &limited_now, now).map(|e| e.id),
            Some("personal".into())
        );
    }

    #[test]
    fn a_session_at_its_limit_marks_its_account() {
        let mut stopped = agent("a", Some("work"), AgentStatus::NeedsFeedback);
        stopped.usage_limit = Some(orion_core::UsageLimit {
            reason: orion_core::LimitReason::RateLimit,
            message: None,
        });
        let fine = agent("b", Some("personal"), AgentStatus::Running);
        let at = accounts_at_limit(&[stopped, fine]);
        assert!(at.contains("work") && !at.contains("personal"));
    }

    #[test]
    fn a_thread_reply_names_the_session_and_keeps_the_words() {
        let a = agent("abcdef1234", Some("work"), AgentStatus::NeedsFeedback);
        let turn = thread_turn(&a, "Work", Some("a plan to approve: X"), "go with 2");
        assert!(turn.starts_with("[orion] The user replied in the Slack thread about session"));
        assert!(turn.contains("(abcdef12, Work, needs you, waiting on: a plan to approve: X)"));
        assert!(turn.ends_with("Their reply: go with 2"));
    }

    #[test]
    fn the_project_is_the_one_worked_in_last_else_the_first() {
        let project = |id: &str, name: &str, order: i64| orion_core::Project {
            id: orion_core::ProjectId(id.into()),
            name: name.into(),
            repo_path: format!("/r/{name}").into(),
            sort_order: order,
        };
        let worktree = |id: &str, project: &str| orion_core::Worktree {
            id: orion_core::WorktreeId(id.into()),
            project_id: orion_core::ProjectId(project.into()),
            path: format!("/r/{id}").into(),
            branch: "main".into(),
            is_main: true,
            sort_order: 0,
        };
        let projects = vec![project("b", "web", 1), project("a", "api", 0)];
        let worktrees = vec![worktree("wa", "a"), worktree("wb", "b")];
        assert_eq!(
            pick_project(&projects, &worktrees, &[]).unwrap().name,
            "api"
        );
        let mut old = agent("old", None, AgentStatus::Finished);
        old.worktree_id = orion_core::WorktreeId("wa".into());
        old.status_changed_at = 1;
        let mut new = agent("new", None, AgentStatus::Running);
        new.worktree_id = orion_core::WorktreeId("wb".into());
        new.status_changed_at = 2;
        assert_eq!(
            pick_project(&projects, &worktrees, &[old, new])
                .unwrap()
                .name,
            "web"
        );
    }

    #[test]
    fn its_launch_allows_its_verbs_and_carries_its_prompt() {
        let (flags, prompt) = launch_extras(Some("guidance".into()));
        assert_eq!(flags[0], "--allowedTools");
        assert!(flags[1].contains("Bash(orion sessions:*)"));
        assert!(prompt.starts_with("guidance\n\n[orion] You are the user's check-in agent"));
    }
}
