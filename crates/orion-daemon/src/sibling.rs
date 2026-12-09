//! `orion spawn "<task>"` from inside an agent session: a new AGENT beside
//! the caller — same WORKTREE (or, with `--worktree <name>`, that worktree
//! of the caller's project, created when the branch has none), same harness
//! unless another is named — that opens on the task as its STARTING PROMPT. The caller's own process is
//! never touched (unlike `orion worktree`, nothing here waits on a turn
//! end), so the model runs it, tells the user, and carries on.

use std::sync::Arc;

use anyhow::{bail, Context, Result};
use orion_core::{AgentId, AgentKind, EntityId, ProjectId, WorktreeId};

use crate::registry::{CreateAgentSpec, Daemon};

/// What orion appends to Claude's system prompt so "start a new orion
/// session that …" becomes one `orion spawn` call instead of the model
/// trying to launch an agent process itself — and so "kick off an agent in
/// a new worktree" becomes `orion spawn --worktree`, a real session on a
/// real worktree row, instead of Claude's Agent tool with worktree
/// isolation: that subagent lives inside this process, in a checkout under
/// `.claude/worktrees/` no orion session ever runs in. Claude, like the
/// worktree guidance (both ride `--append-system-prompt`): codex and cursor
/// have no system-prompt flag.
pub const CLAUDE_SPAWN_GUIDANCE: &str = "[orion] When the user asks you to start a new orion \
session (\"start a new orion session that …\", \"spin up another session to …\", \"open a new \
session for …\"), do not launch an agent process yourself. Run this shell command instead, exactly \
once:\n\n  orion spawn \"<task>\"\n\nwhere <task> is the work the user wants that session to do, \
in their own words — the new session opens on it as its first prompt, so make it self-contained. \
Add `--kind claude|codex|cursor|grok|opencode` only when the user names the harness; otherwise the new session \
matches this one. orion starts it beside this session, in the same worktree, and it shows up in \
the sessions list on its own. When the user wants that agent or session to work in a new \
worktree, on its own branch or in its own checkout (\"kick off an agent in a new worktree to …\"), \
add `--worktree <name>` (the branch name the user gave, or a short kebab-case name for the task; \
`--base <ref>` picks the start point): orion creates the worktree, or takes the existing one on \
that branch, and starts the session there. For another orion project (a different repo), add \
`--project <name>`: the session starts in that project — in its `--worktree` when one is named, \
else in its main checkout. Use this instead of the Agent tool with `isolation: \
\"worktree\"` for that request; subagents that stay in this checkout are fine as they are. This \
session is unaffected: carry on with whatever else the user asked, and if starting the session was \
the whole request, tell the user in one line that it is running. If the command fails, report the \
error.";

/// The first free `agent-N` among `taken` — the same default the TUI's
/// name prompt offers, which is what makes the new row eligible for
/// AUTO-TITLE (the daemon titles only rows created on the default name).
pub(crate) fn sibling_name(taken: &[String]) -> String {
    (1..)
        .map(|n| format!("agent-{n}"))
        .find(|candidate| !taken.contains(candidate))
        .expect("an unbounded counter always finds a free name")
}

/// What `orion spawn` runs the new session on: a harness `kind` and/or a
/// registry id `harness` (a Claude account's — `--account`, or a preset's
/// pinned harness), which wins; and the model and effort to launch at
/// (a preset's). All None: the caller's harness, model and effort.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Launch {
    pub kind: Option<AgentKind>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl From<Option<AgentKind>> for Launch {
    fn from(kind: Option<AgentKind>) -> Self {
        Launch {
            kind,
            ..Default::default()
        }
    }
}

impl Daemon {
    /// The create spec for a session started beside `id`: its worktree
    /// (`worktree` when given — the `--worktree` target, already resolved), its
    /// harness (and model / effort) unless `kind` overrides — a different
    /// CLI cannot take this one's model name — a default `agent-N` name so
    /// AUTO-TITLE applies, and `starting_prompt` as the first prompt (which
    /// `create_agent` validates). Pure lookup, so it is unit-testable
    /// without a PTY.
    pub(crate) fn sibling_spec(
        &self,
        id: &AgentId,
        launch: &Launch,
        starting_prompt: &str,
        worktree: Option<WorktreeId>,
    ) -> Result<CreateAgentSpec> {
        let caller = self.store.get_agent(id)?.context("agent not found")?;
        if caller.archived {
            bail!("agent is archived");
        }
        let worktree = worktree.unwrap_or_else(|| caller.worktree_id.clone());
        let (_, _, agents, _) = self.store.load_tree()?;
        let taken = agents
            .iter()
            .filter(|a| a.worktree_id == worktree)
            .map(|a| a.name.clone())
            .collect::<Vec<_>>();
        // A named registry id (an account) wins over a bare kind.
        let named = match launch.harness.as_deref().map(str::trim) {
            Some(want) if !want.is_empty() => {
                let all = crate::registry::harness_registry();
                let entry = all
                    .iter()
                    .find(|entry| entry.id == want)
                    .with_context(|| format!("no harness or account `{want}`"))?;
                Some(entry.session_kind())
            }
            _ => None,
        };
        let kind = named
            .as_ref()
            .map(|(kind, _)| *kind)
            .or(launch.kind)
            .unwrap_or(caller.kind);
        // A sibling on the same harness keeps its custom registry id; an
        // override to another harness drops it (an override to Custom
        // without an id is refused at create with its reason).
        let custom_harness = match named {
            Some((_, custom)) => custom,
            None if kind == caller.kind => caller.custom_harness.clone(),
            None => None,
        };
        let same = kind == caller.kind && custom_harness == caller.custom_harness;
        let (model, effort) = if same {
            (caller.model.clone(), caller.effort.clone())
        } else {
            (None, None)
        };
        let model = launch.model.clone().or(model);
        let effort = launch.effort.clone().or(effort);
        Ok(CreateAgentSpec {
            mode: Default::default(),
            worktree,
            name: sibling_name(&taken),
            kind,
            custom_harness,
            model,
            effort,
            auto_title: true,
            starting_prompt: Some(starting_prompt.to_string()),
            pr_url: None,
            automation: None,
        })
    }

    /// `orion spawn`, run by the agent inside its own session: create and
    /// boot a new agent beside it with `starting_prompt` as its first
    /// prompt — in the caller's worktree, or in the worktree of the
    /// caller's project on branch `worktree` (created from `base` when it
    /// has none). `project` (`--project`) aims either at another project:
    /// its worktree on that branch, or with no branch its main checkout.
    /// Returns the new row's id; the upsert reaches every client through
    /// the ordinary create path.
    pub async fn spawn_sibling_agent(
        self: &Arc<Self>,
        id: &AgentId,
        launch: Launch,
        starting_prompt: &str,
        worktree: Option<&str>,
        base: Option<&str>,
        project: Option<&str>,
    ) -> Result<EntityId> {
        // Checked before any worktree is made: a refused spawn leaves no
        // checkout behind.
        let mut spec = self.sibling_spec(id, &launch, starting_prompt, None)?;
        crate::registry::validate_starting_prompt(starting_prompt)?;
        let caller = self.store.get_agent(id)?.context("agent not found")?;
        let current = self
            .store
            .get_worktree(&caller.worktree_id)?
            .context("worktree not found")?;
        let project = self.project_named(&current.project_id, project)?;
        let target = match worktree {
            Some(branch) => Some(self.worktree_for_branch(&project, branch, base).await?.id),
            None if project != current.project_id => Some(self.main_worktree_of(&project)?),
            None => None,
        };
        if target.is_some() {
            spec = self.sibling_spec(id, &launch, starting_prompt, target)?;
        }
        self.create_agent(spec).await
    }

    /// `project`'s main checkout: where `orion spawn --project` starts a
    /// session that names no worktree.
    fn main_worktree_of(&self, project: &ProjectId) -> Result<WorktreeId> {
        let (_, worktrees, _, _) = self.store.load_tree()?;
        worktrees
            .into_iter()
            .find(|w| &w.project_id == project && w.is_main)
            .map(|w| w.id)
            .context("that project has no main checkout — name one with --worktree")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::HookEnv;
    use crate::store::Store;
    use orion_core::{Agent, AgentStatus, Project, ProjectId, Worktree, WorktreeId};

    fn daemon() -> Arc<Daemon> {
        let daemon = Daemon::new(
            Arc::new(Store::open_in_memory().unwrap()),
            HookEnv {
                port: 0,
                token: String::new(),
            },
        );
        daemon
            .store
            .insert_project(&Project {
                id: ProjectId("p".into()),
                name: "p".into(),
                repo_path: "/orion-test/p".into(),
                sort_order: 0,
            })
            .unwrap();
        for (id, is_main) in [("root", true), ("feat", false)] {
            daemon
                .store
                .insert_worktree(&Worktree {
                    id: WorktreeId(id.into()),
                    project_id: ProjectId("p".into()),
                    path: format!("/orion-test/p-{id}").into(),
                    branch: id.into(),
                    is_main,
                    sort_order: 0,
                })
                .unwrap();
        }
        daemon
    }

    fn agent(id: &str, worktree: &str, kind: AgentKind, model: Option<&str>) -> Agent {
        Agent {
            id: AgentId(id.into()),
            worktree_id: WorktreeId(worktree.into()),
            name: id.into(),
            status: AgentStatus::Running,
            archived: false,
            archived_at: 0,
            unseen: false,
            kind,
            custom_harness: None,
            model: model.map(str::to_string),
            effort: model.map(|_| "high".to_string()),
            session_id: Some("s1".into()),
            sort_order: 0,
            status_changed_at: 0,
            alive: false,
            recent_prompts: Vec::new(),
            usage_limit: None,
            automation: None,
        }
    }

    #[test]
    fn sibling_name_is_the_first_free_agent_n() {
        assert_eq!(sibling_name(&[]), "agent-1");
        let taken = ["agent-1", "Fix Login Redirect", "agent-3"]
            .map(String::from)
            .to_vec();
        assert_eq!(sibling_name(&taken), "agent-2");
    }

    #[test]
    fn sibling_spec_lands_in_the_callers_worktree_with_its_harness() {
        let daemon = daemon();
        daemon
            .store
            .insert_agent(&agent("agent-1", "feat", AgentKind::Claude, Some("opus")))
            .unwrap();
        // A row in another worktree does not take a name in this one.
        daemon
            .store
            .insert_agent(&agent("agent-2", "root", AgentKind::Codex, None))
            .unwrap();

        let spec = daemon
            .sibling_spec(
                &AgentId("agent-1".into()),
                &Launch::default(),
                "Fix the login redirect",
                None,
            )
            .unwrap();
        assert_eq!(spec.worktree.to_string(), "feat");
        assert_eq!(spec.name, "agent-2");
        assert_eq!(spec.kind, AgentKind::Claude);
        assert_eq!(spec.model.as_deref(), Some("opus"));
        assert_eq!(spec.effort.as_deref(), Some("high"));
        assert!(spec.auto_title, "a default name earns an auto-title");
        assert_eq!(
            spec.starting_prompt.as_deref(),
            Some("Fix the login redirect")
        );
        assert!(spec.pr_url.is_none());
    }

    #[test]
    fn a_named_harness_drops_the_callers_model_and_effort() {
        let daemon = daemon();
        daemon
            .store
            .insert_agent(&agent("agent-1", "feat", AgentKind::Claude, Some("opus")))
            .unwrap();
        let spec = daemon
            .sibling_spec(
                &AgentId("agent-1".into()),
                &Launch::from(Some(AgentKind::Codex)),
                "Run the tests",
                None,
            )
            .unwrap();
        assert_eq!(spec.kind, AgentKind::Codex);
        assert!(
            spec.model.is_none() && spec.effort.is_none(),
            "a Claude model name means nothing to codex"
        );
        // Naming the caller's own harness keeps its knobs.
        let same = daemon
            .sibling_spec(
                &AgentId("agent-1".into()),
                &Launch::from(Some(AgentKind::Claude)),
                "Run the tests",
                None,
            )
            .unwrap();
        assert_eq!(same.model.as_deref(), Some("opus"));
    }

    #[test]
    fn unknown_and_archived_callers_are_refused() {
        let daemon = daemon();
        // `CreateAgentSpec` is deliberately not Debug (it carries the
        // prompt), so the Err side is taken by hand.
        let missing = daemon
            .sibling_spec(&AgentId("nope".into()), &Launch::default(), "x", None)
            .err()
            .expect("an unknown caller is refused");
        assert!(missing.to_string().contains("agent not found"));

        let mut archived = agent("agent-1", "feat", AgentKind::Claude, None);
        archived.archived = true;
        daemon.store.insert_agent(&archived).unwrap();
        let err = daemon
            .sibling_spec(&AgentId("agent-1".into()), &Launch::default(), "x", None)
            .err()
            .expect("an archived caller is refused");
        assert!(err.to_string().contains("archived"));
    }

    /// `orion spawn --project` with no `--worktree` lands in the other
    /// project's main checkout; a project with none is refused.
    #[test]
    fn another_projects_main_checkout_is_its_is_main_row() {
        let daemon = daemon();
        daemon
            .store
            .insert_project(&Project {
                id: ProjectId("q".into()),
                name: "q".into(),
                repo_path: "/orion-test/q".into(),
                sort_order: 1,
            })
            .unwrap();
        assert!(daemon.main_worktree_of(&ProjectId("q".into())).is_err());
        assert_eq!(
            daemon
                .main_worktree_of(&ProjectId("p".into()))
                .unwrap()
                .to_string(),
            "root"
        );
    }

    /// The prompt itself is `create_agent`'s to validate (blank, NUL, too
    /// long), so a bad one fails there, before any worktree lookup.
    #[tokio::test]
    async fn spawn_sibling_agent_rejects_a_blank_prompt() {
        let daemon = daemon();
        daemon
            .store
            .insert_agent(&agent("agent-1", "feat", AgentKind::Claude, None))
            .unwrap();
        let err = daemon
            .spawn_sibling_agent(
                &AgentId("agent-1".into()),
                Launch::default(),
                " \n ",
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("is empty"), "{err}");
    }
}
