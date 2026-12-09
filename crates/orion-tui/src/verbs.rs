//! The SESSION VERBS: one-shot CLIs that see and steer every session the
//! daemon runs, on every Claude account — `orion sessions`, `last`, `tell`,
//! `answer`, `accounts`, `continue`, and `orion spawn`'s `--preset` /
//! `--account`. The CHECK-IN AGENT works through them from Slack; they
//! work from any terminal too. Each opens its own connection, sends one
//! request the daemon already answers (`Subscribe`'s snapshot,
//! `LastResponse`, `SendTurn`, `Answer`, `ContinueAgentOn`) and prints
//! plain lines a model reads. None ever starts a daemon.

use anyhow::{bail, Result};
use orion_core::codec::{read_frame, write_frame};
use orion_core::harness::HarnessDescriptor;
use orion_core::{
    paths, Agent, AgentKind, AgentStatus, Answer, ClientRequest, Project, ServerEvent, WaitReason,
    Worktree,
};

use crate::agent_presets::AgentPreset;
use crate::ipc::{self, Connection, CLOSED_BEFORE_REPLY, ONE_SHOT_REQ_ID};

/// What the daemon runs, as one `Subscribe` snapshot shows it.
#[derive(Debug, Clone, Default)]
pub struct Tree {
    pub projects: Vec<Project>,
    pub worktrees: Vec<Worktree>,
    pub agents: Vec<Agent>,
}

impl Tree {
    fn worktree(&self, agent: &Agent) -> Option<&Worktree> {
        self.worktrees.iter().find(|w| w.id == agent.worktree_id)
    }

    fn project(&self, agent: &Agent) -> Option<&Project> {
        let worktree = self.worktree(agent)?;
        self.projects.iter().find(|p| p.id == worktree.project_id)
    }

    /// The sessions the verbs speak of: none in a SPARE WORKTREE, and no
    /// archived one unless `all`.
    fn listed(&self, all: bool) -> Vec<&Agent> {
        self.agents
            .iter()
            .filter(|a| all || !a.archived)
            .filter(|a| {
                self.worktree(a)
                    .is_none_or(|w| !orion_core::is_spare_branch(&w.branch))
            })
            .collect()
    }
}

async fn connect(verb: &str) -> Result<Connection> {
    let Ok(stream) = ipc::try_connect(&paths::socket_path()).await else {
        bail!("no orion daemon is running — nothing to {verb}");
    };
    ipc::handshake(stream).await
}

/// The daemon's projects, worktrees and sessions, now.
pub async fn tree() -> Result<Tree> {
    let mut conn = connect("list").await?;
    write_frame(&mut conn.stream, &ClientRequest::Subscribe).await?;
    loop {
        match read_frame::<ServerEvent, _>(&mut conn.stream).await? {
            Some(ServerEvent::Snapshot {
                projects,
                worktrees,
                agents,
                ..
            }) => {
                return Ok(Tree {
                    projects,
                    worktrees,
                    agents,
                })
            }
            Some(_) => continue,
            None => bail!("{CLOSED_BEFORE_REPLY}"),
        }
    }
}

/// The accounts and harnesses this machine knows, labelled as Settings
/// labels them.
fn registry() -> Vec<HarnessDescriptor> {
    crate::config::Config::load().harness_registry()
}

/// The label of the account (or harness) `agent` runs on.
pub fn account_label(all: &[HarnessDescriptor], agent: &Agent) -> String {
    let id = orion_core::harness::registry_id(agent.kind, agent.custom_harness.as_deref());
    all.iter()
        .find(|e| e.id == id)
        .map(|e| e.display_label().to_string())
        .unwrap_or_else(|| id.to_string())
}

/// The Claude accounts a session can run on or move to.
fn claude_accounts(all: &[HarnessDescriptor]) -> Vec<&HarnessDescriptor> {
    all.iter()
        .filter(|e| e.enabled && e.takes_claude_sessions())
        .collect()
}

/// The Claude account `want` names: its id, `default` for the default
/// account, or a word of its label (any case).
pub fn find_account<'a>(all: &'a [HarnessDescriptor], want: &str) -> Result<&'a HarnessDescriptor> {
    let accounts = claude_accounts(all);
    let want = want.trim().to_lowercase();
    let want = match want.as_str() {
        "default" => AgentKind::Claude.as_str().to_string(),
        _ => want,
    };
    let exact = accounts.iter().find(|e| e.id.to_lowercase() == want);
    let labelled: Vec<&&HarnessDescriptor> = accounts
        .iter()
        .filter(|e| e.display_label().to_lowercase().contains(&want))
        .collect();
    match (exact, labelled.as_slice()) {
        (Some(found), _) => Ok(found),
        (None, [only]) => Ok(only),
        _ => {
            let names: Vec<String> = accounts
                .iter()
                .map(|e| format!("{} ({})", e.id, e.display_label()))
                .collect();
            bail!(
                "no single Claude account matches `{want}` — the accounts are: {}",
                names.join(", ")
            )
        }
    }
}

/// A short id: the first 8 characters, more when another session shares
/// them.
fn short_id(tree: &Tree, agent: &Agent) -> String {
    let id = agent.id.as_str();
    for len in [8, 12, 16] {
        let short: String = id.chars().take(len).collect();
        let shared = tree
            .agents
            .iter()
            .filter(|a| a.id.as_str().starts_with(&short))
            .count();
        if shared <= 1 {
            return short;
        }
    }
    id.to_string()
}

/// How long ago `at_ms` was: `now`, `12m`, `3h`, `2d`.
fn ago(at_ms: i64, now_ms: i64) -> String {
    match at_ms {
        ..=0 => "-".into(),
        at => crate::hosts::ago_short((now_ms - at) / 1000),
    }
}

/// One session as a line: id, status, account, name, kind, how long.
fn row(tree: &Tree, all: &[HarnessDescriptor], agent: &Agent, now_ms: i64) -> String {
    let kind = agent
        .automation
        .as_deref()
        .and_then(orion_core::automation::name)
        .map(|n| format!("  [{n}]"))
        .unwrap_or_default();
    format!(
        "{}  {}  {}  {}{kind}  {}",
        short_id(tree, agent),
        agent.status_word(),
        account_label(all, agent),
        agent.name,
        ago(agent.status_changed_at, now_ms)
    )
}

/// Whether `project` answers to `want`: its name or folder, or the start
/// of either, any case.
fn project_matches(project: &Project, want: &str) -> bool {
    let want = want.trim().to_lowercase();
    [
        project.name.to_lowercase(),
        Project::folder_name(&project.repo_path).to_lowercase(),
    ]
    .iter()
    .any(|n| n.starts_with(&want))
}

/// `orion sessions`, as text.
pub fn sessions_text(
    tree: &Tree,
    all: &[HarnessDescriptor],
    archived: bool,
    project: Option<&str>,
    account: Option<&str>,
    now_ms: i64,
) -> Result<String> {
    let account = match account {
        Some(want) => Some(find_account(all, want)?.id.clone()),
        None => None,
    };
    let listed: Vec<&Agent> = tree
        .listed(archived)
        .into_iter()
        .filter(|a| {
            project.is_none_or(|want| tree.project(a).is_some_and(|p| project_matches(p, want)))
        })
        .filter(|a| {
            account.as_deref().is_none_or(|want| {
                orion_core::harness::registry_id(a.kind, a.custom_harness.as_deref()) == want
            })
        })
        .collect();
    if listed.is_empty() {
        return Ok("no sessions match.".into());
    }
    let mut projects: Vec<&Project> = tree.projects.iter().collect();
    projects.sort_by_key(|p| p.sort_order);
    let mut out = Vec::new();
    for p in projects {
        let mut worktrees: Vec<&Worktree> = tree
            .worktrees
            .iter()
            .filter(|w| w.project_id == p.id)
            .collect();
        worktrees.sort_by_key(|w| (!w.is_main, w.sort_order));
        let mut header = false;
        for w in worktrees {
            let mut here: Vec<&&Agent> = listed.iter().filter(|a| a.worktree_id == w.id).collect();
            if here.is_empty() {
                continue;
            }
            here.sort_by_key(|a| a.sort_order);
            if !header {
                out.push(format!("{}:", p.name));
                header = true;
            }
            out.push(format!("  {}:", w.branch));
            for a in here {
                out.push(format!("    {}", row(tree, all, a, now_ms)));
            }
        }
    }
    let accounts: std::collections::BTreeSet<String> =
        listed.iter().map(|a| account_label(all, a)).collect();
    let count = |word: &str| listed.iter().filter(|a| a.status_word() == word).count();
    let mut tally = vec![
        format!("{} working", count("working")),
        format!("{} need you", count("needs you")),
    ];
    for (word, label) in [
        ("stopped on a usage limit", "at a usage limit"),
        ("crashed", "crashed"),
    ] {
        if count(word) > 0 {
            tally.push(format!("{} {label}", count(word)));
        }
    }
    out.push(String::new());
    out.push(format!(
        "{} sessions on {} account{}: {}.",
        listed.len(),
        accounts.len(),
        if accounts.len() == 1 { "" } else { "s" },
        tally.join(", ")
    ));
    Ok(out.join("\n"))
}

/// The session `query` names: its id, an id prefix of 4 or more, its
/// name (any case), or the one session whose name holds it.
pub fn resolve<'a>(tree: &'a Tree, query: &str) -> Result<&'a Agent> {
    let q = query.trim();
    if q.is_empty() {
        bail!("name a session: its id (or the start of it) or its name");
    }
    let listed: Vec<&'a Agent> = tree.listed(true);
    if let Some(a) = listed.iter().find(|a| a.id.as_str() == q) {
        return Ok(a);
    }
    let lower = q.to_lowercase();
    // An archived session counts only when no live one matches.
    fn live<'a>(hits: Vec<&'a Agent>) -> Vec<&'a Agent> {
        let open: Vec<&'a Agent> = hits.iter().copied().filter(|a| !a.archived).collect();
        match open.is_empty() {
            true => hits,
            false => open,
        }
    }
    let matching = |keep: &dyn Fn(&Agent) -> bool| -> Vec<&'a Agent> {
        live(listed.iter().copied().filter(|a| keep(a)).collect())
    };
    let tiers: [Vec<&'a Agent>; 3] = [
        match q.len() >= 4 {
            true => matching(&|a| a.id.as_str().starts_with(q)),
            false => Vec::new(),
        },
        matching(&|a| a.name.to_lowercase() == lower),
        matching(&|a| a.name.to_lowercase().contains(&lower)),
    ];
    let all = registry();
    for hits in tiers {
        match hits.as_slice() {
            [] => continue,
            [only] => return Ok(only),
            many => {
                let now = orion_core::clock::now_ms();
                let lines: Vec<String> = many
                    .iter()
                    .map(|a| format!("  {}", row(tree, &all, a, now)))
                    .collect();
                bail!(
                    "`{q}` matches {} sessions — name one by its id:\n{}",
                    many.len(),
                    lines.join("\n")
                );
            }
        }
    }
    bail!("no session matches `{q}` — `orion sessions` lists them")
}

/// What a session waits on, in words, when it does.
fn waiting_on(agent: &Agent, reason: Option<&WaitReason>) -> Option<String> {
    if let Some(limit) = agent.limit_reached() {
        return Some(format!(
            "it stopped on a usage limit ({}) — `orion continue {} --on <account> --then \"carry on\"` moves it",
            limit.words(),
            agent.id.as_str().chars().take(8).collect::<String>()
        ));
    }
    if agent.status != AgentStatus::NeedsFeedback && agent.status != AgentStatus::Terminated {
        return None;
    }
    Some(match reason {
        Some(reason) => reason.describe(),
        None if agent.status == AgentStatus::Terminated => "it crashed".into(),
        None => "your answer".into(),
    })
}

/// `orion sessions`.
pub async fn sessions(all: bool, project: Option<String>, account: Option<String>) -> Result<()> {
    let tree = tree().await?;
    let text = sessions_text(
        &tree,
        &registry(),
        all,
        project.as_deref(),
        account.as_deref(),
        orion_core::clock::now_ms(),
    )?;
    println!("{text}");
    Ok(())
}

/// `orion last <session>`.
pub async fn last(query: &str) -> Result<()> {
    let tree = tree().await?;
    let agent = resolve(&tree, query)?;
    let mut conn = connect("read").await?;
    let req_id = ONE_SHOT_REQ_ID;
    write_frame(
        &mut conn.stream,
        &ClientRequest::LastResponse {
            req_id,
            id: agent.id.clone(),
        },
    )
    .await?;
    let (text, reason) = loop {
        match read_frame::<ServerEvent, _>(&mut conn.stream).await? {
            Some(ServerEvent::LastResponse {
                req_id: r,
                text,
                reason,
            }) if r == req_id => break (text, reason),
            Some(ServerEvent::Error {
                req_id: Some(r),
                message,
            }) if r == req_id => bail!("{message}"),
            Some(_) => continue,
            None => bail!("{CLOSED_BEFORE_REPLY}"),
        }
    };
    let all = registry();
    println!("{}", row(&tree, &all, agent, orion_core::clock::now_ms()));
    println!();
    match text.as_deref().map(str::trim) {
        Some(said) if !said.is_empty() => println!("{said}"),
        _ => println!("(it has said nothing yet)"),
    }
    if let Some(waits) = waiting_on(agent, reason.as_ref()) {
        println!();
        println!("Waiting on: {waits}");
    }
    Ok(())
}

/// `orion tell <session> <text>`.
pub async fn tell(query: &str, text: &str, anyway: bool) -> Result<()> {
    let text = text.trim();
    if text.is_empty() {
        bail!("say what to tell it: `orion tell <session> <text>`");
    }
    let tree = tree().await?;
    let agent = resolve(&tree, query)?;
    if orion_core::env::non_empty(orion_core::env::AGENT_ID).as_deref() == Some(agent.id.as_str()) {
        bail!("that's this session — carry on here instead");
    }
    if agent.archived {
        bail!("{} is archived", agent.name);
    }
    if agent.status == AgentStatus::NeedsFeedback && agent.limit_reached().is_none() && !anyway {
        bail!(
            "{} is waiting on an answer — use `orion answer` (or --anyway to send this as its next turn)",
            agent.name
        );
    }
    let mut conn = connect("tell").await?;
    let req_id = ONE_SHOT_REQ_ID;
    write_frame(
        &mut conn.stream,
        &ClientRequest::SendTurn {
            req_id,
            id: agent.id.clone(),
            text: text.to_string(),
            cols: DEFAULT_COLS,
            rows: DEFAULT_ROWS,
        },
    )
    .await?;
    ipc::await_ack(&mut conn, req_id).await?;
    println!(
        "sent to {} ({}); it is working on it now. Check back with `orion last {}`.",
        agent.name,
        account_label(&registry(), agent),
        short_id(&tree, agent)
    );
    Ok(())
}

/// The size a CLI booted for a turn starts at: the daemon's default PTY.
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;

/// `orion answer <session> …`.
pub async fn answer(query: &str, answer: Answer) -> Result<()> {
    let tree = tree().await?;
    let agent = resolve(&tree, query)?;
    if agent.status != AgentStatus::NeedsFeedback {
        bail!(
            "{} isn't waiting on anything ({}) — use `orion tell` to give it its next instruction",
            agent.name,
            agent.status_word()
        );
    }
    if agent.limit_reached().is_some() {
        bail!(
            "{} stopped on a usage limit, not a question — `orion continue {} --on <account> --then \"carry on\"` moves it",
            agent.name,
            short_id(&tree, agent)
        );
    }
    let said = match &answer {
        Answer::ApprovePlan => "approved its plan".to_string(),
        Answer::Option(n) => format!("picked option {}", n + 1),
        Answer::Text(t) => format!("answered \"{t}\""),
        Answer::Steer(t) => format!("asked for changes: \"{t}\""),
        Answer::Answers(_) => "answered".to_string(),
    };
    let mut conn = connect("answer").await?;
    let req_id = ONE_SHOT_REQ_ID;
    write_frame(
        &mut conn.stream,
        &ClientRequest::Answer {
            req_id,
            id: agent.id.clone(),
            answer,
        },
    )
    .await?;
    ipc::await_ack(&mut conn, req_id).await?;
    println!("{said} for {}; it is working again.", agent.name);
    Ok(())
}

/// `orion accounts`, as text.
pub fn accounts_text(tree: &Tree, all: &[HarnessDescriptor]) -> String {
    let mut out = Vec::new();
    for entry in claude_accounts(all) {
        let on: Vec<&Agent> = tree
            .listed(false)
            .into_iter()
            .filter(|a| {
                orion_core::harness::registry_id(a.kind, a.custom_harness.as_deref()) == entry.id
            })
            .collect();
        let limited = on.iter().filter(|a| a.limit_reached().is_some()).count();
        let mut line = format!(
            "{}  {}  {} session{}",
            entry.id,
            entry.display_label(),
            on.len(),
            if on.len() == 1 { "" } else { "s" }
        );
        if limited > 0 {
            line.push_str(&format!(", {limited} stopped on a usage limit"));
        }
        out.push(line);
    }
    if out.is_empty() {
        return "no Claude accounts are set up.".into();
    }
    out.join("\n")
}

/// `orion accounts`.
pub async fn accounts() -> Result<()> {
    let tree = tree().await?;
    println!("{}", accounts_text(&tree, &registry()));
    Ok(())
}

/// `orion continue <session> --on <account> [--then <text>]`.
pub async fn continue_on(query: &str, account: &str, then: Option<String>) -> Result<()> {
    let tree = tree().await?;
    let agent = resolve(&tree, query)?;
    let all = registry();
    let target = find_account(&all, account)?;
    let mut conn = connect("move").await?;
    let req_id = ONE_SHOT_REQ_ID;
    let then = then.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    write_frame(
        &mut conn.stream,
        &ClientRequest::ContinueAgentOn {
            req_id,
            id: agent.id.clone(),
            harness: target.id.clone(),
            then: then.clone(),
        },
    )
    .await?;
    ipc::await_ack(&mut conn, req_id).await?;
    match then {
        Some(_) => println!(
            "{} now runs on {}, same conversation, and is carrying on with what you said.",
            agent.name,
            target.display_label()
        ),
        None => println!(
            "{} now runs on {}, same conversation; it is at its input box — use `orion tell` to carry on.",
            agent.name,
            target.display_label()
        ),
    }
    Ok(())
}

/// `orion spawn`'s options beyond the task.
#[derive(Debug, Clone, Default)]
pub struct SpawnOptions {
    pub kind: Option<AgentKind>,
    pub worktree: Option<String>,
    pub base: Option<String>,
    pub project: Option<String>,
    pub preset: Option<String>,
    pub account: Option<String>,
}

/// The preset `want` names: its name, any case, or the one whose name
/// starts with it.
pub fn find_preset(presets: &[AgentPreset], want: &str) -> Result<AgentPreset> {
    let want = want.trim().to_lowercase();
    let exact = presets.iter().find(|p| p.name.to_lowercase() == want);
    let starts: Vec<&AgentPreset> = presets
        .iter()
        .filter(|p| p.name.to_lowercase().starts_with(&want))
        .collect();
    match (exact, starts.as_slice()) {
        (Some(p), _) | (None, &[p]) => Ok(p.clone().with_builtin_text()),
        _ => {
            let names: Vec<&str> = presets.iter().map(|p| p.name.as_str()).collect();
            bail!(
                "no single preset matches `{want}` — the presets are: {}",
                names.join(", ")
            )
        }
    }
}

/// `orion spawn --presets`, as text: each preset and the first line of
/// what it says.
pub fn presets_text(presets: &[AgentPreset]) -> String {
    presets
        .iter()
        .map(|p| {
            let p = p.clone().with_builtin_text();
            let first = p
                .text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("(the task alone)");
            let first: String = first.chars().take(100).collect();
            format!("{}  —  {first}", p.name)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The task and launch `orion spawn` sends, a preset composed in.
pub fn spawn_launch(
    task: &str,
    opts: &SpawnOptions,
    presets: &[AgentPreset],
    all: &[HarnessDescriptor],
) -> Result<(String, ipc::SpawnLaunch)> {
    let mut launch = ipc::SpawnLaunch {
        kind: opts.kind,
        ..Default::default()
    };
    let mut task = task.trim().to_string();
    if let Some(want) = &opts.preset {
        let preset = find_preset(presets, want)?;
        task = preset.compose(&task);
        if !preset.follows_box() && opts.kind.is_none() && opts.account.is_none() {
            let id =
                orion_core::harness::registry_id(preset.kind, preset.custom_harness.as_deref());
            if !id.is_empty() {
                launch.harness_label = all
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| e.display_label().to_string());
                launch.harness = Some(id.to_string());
            }
        }
        launch.model = preset.model.clone();
        launch.effort = preset.effort.clone();
    }
    if let Some(want) = &opts.account {
        let account = find_account(all, want)?;
        launch.harness = Some(account.id.clone());
        launch.harness_label = Some(account.display_label().to_string());
        launch.kind = None;
    }
    if task.trim().is_empty() {
        bail!(
            "the task is empty — `orion spawn \"<task>\"` needs the work the new session starts on"
        );
    }
    Ok((task, launch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use orion_core::{AgentId, ProjectId, WorktreeId};

    fn agent(
        id: &str,
        name: &str,
        worktree: &str,
        account: Option<&str>,
        status: AgentStatus,
    ) -> Agent {
        Agent {
            id: AgentId(id.into()),
            worktree_id: WorktreeId(worktree.into()),
            name: name.into(),
            status,
            archived: false,
            archived_at: 0,
            unseen: false,
            status_changed_at: 1_000,
            kind: AgentKind::Claude,
            custom_harness: account.map(str::to_string),
            model: None,
            effort: None,
            session_id: None,
            sort_order: 0,
            alive: true,
            recent_prompts: vec![],
            usage_limit: None,
            automation: None,
        }
    }

    fn tree() -> Tree {
        Tree {
            projects: vec![Project {
                id: ProjectId("p".into()),
                name: "web".into(),
                repo_path: "/r/web".into(),
                sort_order: 0,
            }],
            worktrees: vec![
                Worktree {
                    id: WorktreeId("w".into()),
                    project_id: ProjectId("p".into()),
                    path: "/r/web".into(),
                    branch: "main".into(),
                    is_main: true,
                    sort_order: 0,
                },
                Worktree {
                    id: WorktreeId("s".into()),
                    project_id: ProjectId("p".into()),
                    path: "/r/spare".into(),
                    branch: format!("{}1", orion_core::SPARE_PREFIX),
                    is_main: false,
                    sort_order: 1,
                },
            ],
            agents: vec![
                agent("aaaa1111", "auth refactor", "w", None, AgentStatus::Running),
                agent(
                    "aaaa2222",
                    "billing export",
                    "w",
                    Some("work"),
                    AgentStatus::NeedsFeedback,
                ),
                agent("bbbb3333", "spare", "s", None, AgentStatus::Fresh),
            ],
        }
    }

    fn registry() -> Vec<HarnessDescriptor> {
        let accounts = vec![orion_core::claude_account::ClaudeAccount {
            id: "work".into(),
            config_dir: "~/.claude-work".into(),
            name: String::new(),
            enabled: true,
        }];
        orion_core::harness::registry(&Default::default(), &accounts)
    }

    #[test]
    fn sessions_list_every_account_and_leave_spares_out() {
        let text = sessions_text(&tree(), &registry(), false, None, None, 61_000).unwrap();
        assert!(text.contains("web:\n  main:"), "{text}");
        assert!(text.contains("aaaa1111  working  "), "{text}");
        assert!(
            text.contains("aaaa2222  needs you  work  billing export  1m"),
            "{text}"
        );
        assert!(!text.contains("spare"), "{text}");
        assert!(
            text.ends_with("2 sessions on 2 accounts: 1 working, 1 need you."),
            "{text}"
        );
        let work = sessions_text(&tree(), &registry(), false, None, Some("work"), 61_000).unwrap();
        assert!(!work.contains("auth refactor") && work.contains("billing export"));
        assert!(sessions_text(&tree(), &registry(), false, None, Some("nope"), 0).is_err());
    }

    #[test]
    fn a_session_is_found_by_id_prefix_or_name() {
        let tree = tree();
        assert_eq!(resolve(&tree, "aaaa2").unwrap().name, "billing export");
        assert_eq!(
            resolve(&tree, "Auth Refactor").unwrap().id.as_str(),
            "aaaa1111"
        );
        assert_eq!(resolve(&tree, "billing").unwrap().id.as_str(), "aaaa2222");
        let ambiguous = resolve(&tree, "aaaa").unwrap_err().to_string();
        assert!(ambiguous.contains("matches 2 sessions"), "{ambiguous}");
        assert!(resolve(&tree, "nothing like it").is_err());
    }

    #[test]
    fn accounts_list_their_sessions() {
        let text = accounts_text(&tree(), &registry());
        assert!(text.contains("work  "), "{text}");
        assert!(
            text.lines()
                .any(|l| l.starts_with("claude ") && l.ends_with("1 session")),
            "{text}"
        );
        assert_eq!(find_account(&registry(), "default").unwrap().id, "claude");
        assert_eq!(find_account(&registry(), "WORK").unwrap().id, "work");
    }

    #[test]
    fn a_preset_composes_the_task_and_an_account_wins() {
        let preset = AgentPreset {
            name: "Bug fixer".into(),
            kind: AgentKind::Claude,
            custom_harness: Some("work".into()),
            follow_box: Some(false),
            model: Some("opus".into()),
            effort: Some("high".into()),
            text: "Fix this bug: {task}".into(),
            skip_task: false,
            system: None,
        };
        let opts = SpawnOptions {
            preset: Some("bug".into()),
            ..Default::default()
        };
        let (task, launch) =
            spawn_launch("LIN-1", &opts, std::slice::from_ref(&preset), &registry()).unwrap();
        assert_eq!(task, "Fix this bug: LIN-1");
        assert_eq!(launch.harness.as_deref(), Some("work"));
        assert_eq!(launch.model.as_deref(), Some("opus"));
        let opts = SpawnOptions {
            preset: Some("bug".into()),
            account: Some("default".into()),
            ..Default::default()
        };
        let (_, launch) =
            spawn_launch("LIN-1", &opts, std::slice::from_ref(&preset), &registry()).unwrap();
        assert_eq!(launch.harness.as_deref(), Some("claude"));
        assert!(spawn_launch("", &SpawnOptions::default(), &[], &registry()).is_err());
        assert!(spawn_launch(
            "x",
            &SpawnOptions {
                preset: Some("zzz".into()),
                ..Default::default()
            },
            &[preset],
            &registry()
        )
        .is_err());
    }

    #[test]
    fn ago_reads_short() {
        assert_eq!(ago(0, 5_000), "-");
        assert_eq!(ago(1_000, 41_000), "now");
        assert_eq!(ago(1, 7_200_001), "2h");
    }
}
