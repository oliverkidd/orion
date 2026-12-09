//! SQLite persistence. Write volume is trivial (entity CRUD + status
//! changes), so a mutex-guarded connection is sufficient — no ORM, no
//! connection pool.

use crate::session_title::TitleState;
use anyhow::{Context, Result};
use orion_core::clock::now_ms;
use orion_core::{
    Agent, AgentId, AgentKind, AgentStatus, Link, LinkId, PrSeen, Project, ProjectId, PromptEntry,
    TerminalId, TerminalTab, UsageLimit, Worktree, WorktreeId, RECENT_PROMPTS_KEPT,
};
use rusqlite::{params, Connection, OptionalExtension as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MIGRATIONS: &[&str] = &[
    // 1: initial schema
    "
    CREATE TABLE projects (
      id          TEXT PRIMARY KEY,
      name        TEXT NOT NULL,
      repo_path   TEXT NOT NULL UNIQUE,
      sort_order  INTEGER NOT NULL DEFAULT 0,
      created_at  INTEGER NOT NULL
    );
    CREATE TABLE worktrees (
      id          TEXT PRIMARY KEY,
      project_id  TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
      path        TEXT NOT NULL,
      branch      TEXT NOT NULL,
      is_main     INTEGER NOT NULL DEFAULT 0,
      sort_order  INTEGER NOT NULL DEFAULT 0,
      created_at  INTEGER NOT NULL,
      UNIQUE (project_id, path)
    );
    CREATE TABLE agents (
      id                TEXT PRIMARY KEY,
      worktree_id       TEXT NOT NULL REFERENCES worktrees(id) ON DELETE CASCADE,
      name              TEXT NOT NULL,
      status            TEXT NOT NULL DEFAULT 'fresh',
      archived          INTEGER NOT NULL DEFAULT 0,
      claude_session_id TEXT,
      sort_order        INTEGER NOT NULL DEFAULT 0,
      created_at        INTEGER NOT NULL,
      status_changed_at INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE terminals (
      id          TEXT PRIMARY KEY,
      worktree_id TEXT NOT NULL REFERENCES worktrees(id) ON DELETE CASCADE,
      name        TEXT NOT NULL DEFAULT 'shell',
      sort_order  INTEGER NOT NULL DEFAULT 0,
      created_at  INTEGER NOT NULL
    );
    CREATE TABLE ui_state (
      id    INTEGER PRIMARY KEY CHECK (id = 1),
      json  TEXT NOT NULL
    );
    ",
    // 2: project group dividers
    "
    ALTER TABLE projects ADD COLUMN divider_after INTEGER NOT NULL DEFAULT 0;
    ",
    // 3: divider labels
    "
    ALTER TABLE projects ADD COLUMN divider_label TEXT;
    ",
    // 4: agent kind (claude | codex); claude_session_id doubles as the
    // resume id for whichever kind the agent runs.
    "
    ALTER TABLE agents ADD COLUMN kind TEXT NOT NULL DEFAULT 'claude';
    ",
    // 5: pinned agents — the PIN feature was removed on 2026-08-28; the
    //    column stays (unread) rather than costing a table rebuild
    "
    ALTER TABLE agents ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
    ",
    // 6: pinned worktrees (same story as 5)
    "
    ALTER TABLE worktrees ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
    ",
    // 7: the leading divider — drawn above the whole list, owned by the
    // first project
    "
    ALTER TABLE projects ADD COLUMN divider_before INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE projects ADD COLUMN divider_before_label TEXT;
    ",
    // 8: per-worktree todo notes
    "
    CREATE TABLE todos (
      id          TEXT PRIMARY KEY,
      worktree_id TEXT NOT NULL REFERENCES worktrees(id) ON DELETE CASCADE,
      text        TEXT NOT NULL,
      done        INTEGER NOT NULL DEFAULT 0,
      sort_order  INTEGER NOT NULL DEFAULT 0,
      created_at  INTEGER NOT NULL
    );
    ",
    // 9: per-agent model/effort launch options (NULL = CLI default)
    "
    ALTER TABLE agents ADD COLUMN model TEXT;
    ALTER TABLE agents ADD COLUMN effort TEXT;
    ",
    // 10: todos gain a project scope — exactly one of project_id /
    // worktree_id is set. Table rebuild: SQLite can't relax the old
    // NOT NULL worktree_id in place. Existing rows stay worktree-owned.
    "
    CREATE TABLE todos_new (
      id          TEXT PRIMARY KEY,
      project_id  TEXT REFERENCES projects(id) ON DELETE CASCADE,
      worktree_id TEXT REFERENCES worktrees(id) ON DELETE CASCADE,
      text        TEXT NOT NULL,
      done        INTEGER NOT NULL DEFAULT 0,
      sort_order  INTEGER NOT NULL DEFAULT 0,
      created_at  INTEGER NOT NULL,
      CHECK ((project_id IS NULL) <> (worktree_id IS NULL))
    );
    INSERT INTO todos_new (id, worktree_id, text, done, sort_order, created_at)
      SELECT id, worktree_id, text, done, sort_order, created_at FROM todos;
    DROP TABLE todos;
    ALTER TABLE todos_new RENAME TO todos;
    ",
    // 11: when the agent was archived (orders the ARCHIVED group
    // newest-first; 0 for rows archived before this migration)
    "
    ALTER TABLE agents ADD COLUMN archived_at INTEGER NOT NULL DEFAULT 0;
    ",
    // 12: sessions created with the generated default name await one
    // agent-driven auto-title (`orion rename` from inside the CLI);
    // cleared by the first rename, user- or agent-made. Daemon-internal —
    // never leaves the store, so pre-existing rows defaulting to 0 simply
    // keep their names.
    "
    ALTER TABLE agents ADD COLUMN auto_title_pending INTEGER NOT NULL DEFAULT 0;
    ",
    // 13: workspaces — named project groups, exactly one open (`active`) at
    // a time. Every install gets the built-in 'default' workspace and all
    // pre-existing projects move into it. The new projects column stays
    // nullable (SQLite forbids a non-NULL default on an added REFERENCES
    // column); reads COALESCE to 'default'.
    "
    CREATE TABLE workspaces (
      id          TEXT PRIMARY KEY,
      name        TEXT NOT NULL UNIQUE,
      active      INTEGER NOT NULL DEFAULT 0,
      created_at  INTEGER NOT NULL
    );
    INSERT INTO workspaces (id, name, active, created_at) VALUES ('default', 'default', 1, 0);
    ALTER TABLE projects ADD COLUMN workspace_id TEXT REFERENCES workspaces(id);
    UPDATE projects SET workspace_id = 'default';
    ",
    // 14: workspaces are free-form groupings, so the same repo may be added
    // to any number of them — uniqueness moves from a global repo_path
    // constraint to (workspace, repo_path). Table rebuild: SQLite can't
    // drop the inline UNIQUE. Runs with foreign keys off (see migrate())
    // so the DROP doesn't cascade into worktrees/agents/terminals/todos.
    "
    CREATE TABLE projects_new (
      id          TEXT PRIMARY KEY,
      name        TEXT NOT NULL,
      repo_path   TEXT NOT NULL,
      sort_order  INTEGER NOT NULL DEFAULT 0,
      created_at  INTEGER NOT NULL,
      divider_after INTEGER NOT NULL DEFAULT 0,
      divider_label TEXT,
      divider_before INTEGER NOT NULL DEFAULT 0,
      divider_before_label TEXT,
      workspace_id TEXT REFERENCES workspaces(id)
    );
    INSERT INTO projects_new (id, name, repo_path, sort_order, created_at, divider_after, divider_label, divider_before, divider_before_label, workspace_id)
      SELECT id, name, repo_path, sort_order, created_at, divider_after, divider_label, divider_before, divider_before_label, workspace_id FROM projects;
    DROP TABLE projects;
    ALTER TABLE projects_new RENAME TO projects;
    CREATE UNIQUE INDEX projects_workspace_repo ON projects (COALESCE(workspace_id, 'default'), repo_path);
    ",
    // 15: todos are now "notes" everywhere — rename the table to match.
    "
    ALTER TABLE todos RENAME TO notes;
    ",
    // 16: per-worktree links — pull requests, tickets, docs. Worktree-only
    // (unlike notes): a link describes the branch's work, and a project's
    // links would be the same for every checkout.
    "
    CREATE TABLE links (
      id          TEXT PRIMARY KEY,
      worktree_id TEXT NOT NULL REFERENCES worktrees(id) ON DELETE CASCADE,
      url         TEXT NOT NULL,
      sort_order  INTEGER NOT NULL DEFAULT 0,
      created_at  INTEGER NOT NULL
    );
    ",
    // 17: how far the user has read into a pull request's conversation.
    // Keyed by URL rather than worktree — the PR is the thing that grows
    // comments, it outlives the checkout, and the same one can be pinned to
    // more than one of them.
    "
    CREATE TABLE pr_seen (
      url      TEXT PRIMARY KEY,
      marker   TEXT NOT NULL,
      seen_at  INTEGER NOT NULL
    );
    ",
    // 18: project group dividers are gone (migrations 2, 3 and 7 added
    // them; 14 carried them through the table rebuild). Plain columns with
    // no index or constraint, so DROP COLUMN is enough.
    "
    ALTER TABLE projects DROP COLUMN divider_after;
    ALTER TABLE projects DROP COLUMN divider_label;
    ALTER TABLE projects DROP COLUMN divider_before;
    ALTER TABLE projects DROP COLUMN divider_before_label;
    ",
    // 19: a turn finished while nobody was looking (see `Agent::unseen`).
    // Set by `set_agent_status` on a live → finished flip, cleared by
    // `mark_agent_seen`, by leaving `finished`, and by archiving.
    "
    ALTER TABLE agents ADD COLUMN unseen INTEGER NOT NULL DEFAULT 0;
    ",
    // 20: the Claude Cloud session a row launched, read off the
    // `claude --cloud` spawn's output; NULL for every local row. Cloud
    // sessions are gone (30 archived their rows); the column stays unread.
    "
    ALTER TABLE agents ADD COLUMN cloud_session_id TEXT;
    ",
    // 21: notes are gone (migration 8 created them as `todos`, 10 gave them
    // a project scope, 15 renamed the table). Nothing else references the
    // table, so a plain DROP retires the feature and its rows.
    "
    DROP TABLE IF EXISTS notes;
    ",
    // 22: the PR URL that scopes a Claude AGENT created from an OPEN PRS
    // row. Nullable and request-driven: every existing AGENT remains an
    // ordinary session, while a PR-created one can rebuild its appended
    // system prompt after a daemon restart or RESUME.
    "
    ALTER TABLE agents ADD COLUMN pr_url TEXT;
    ",
    // 23: the title Claude Code itself holds for the row's session — what
    // `/rename` set inside the CLI, or what orion last pushed into it
    // through the UserPromptSubmit hook reply (CLAUDE TITLE SYNC, see
    // `session_title.rs`). Compared with `name` to keep the two tied
    // without either side undoing the other's newer choice; NULL until
    // the first sync, so every existing row simply starts unsynced.
    "
    ALTER TABLE agents ADD COLUMN claude_title TEXT;
    ",
    // 24: RECENT PROMPTS — the newest few prompts typed into the session,
    // as a JSON array of `PromptEntry` (oldest first), for the SESSIONS
    // PANEL's history lines. A bounded list on the row rather than a
    // table: it is read with every row and pruned on every write.
    // NULL (the empty history) for every row that predates the capture.
    "
    ALTER TABLE agents ADD COLUMN recent_prompts TEXT;
    ",
    // 25: the GitHub issue an ISSUE SESSION was launched for (the ISSUES
    // MODAL's prompt and preset launches). Nullable and request-driven
    // like `pr_url`: every existing AGENT remains an ordinary session, and
    // an issue-created one rebuilds its issue context on every spawn.
    "
    ALTER TABLE agents ADD COLUMN issue_url TEXT;
    ",
    // 26: the command a RUN TERMINAL runs (`r` on a worktree starts the
    // project's run command). Nullable: every existing terminal stays a
    // plain shell tab.
    "
    ALTER TABLE terminals ADD COLUMN run_command TEXT;
    ",
    // 27: the custom harness registry id for `AgentKind::Custom` rows —
    // and, since 32, the Claude account a `claude` row runs on. Nullable:
    // every other built-in harness reads its kind column alone.
    "
    ALTER TABLE agents ADD COLUMN custom_harness TEXT;
    ",
    // 28: workspaces are gone (13 created them, 14 let one repo sit in
    // several) — every project is in one list again. A repo that sat in
    // two workspaces was two rows: the older row survives and takes the
    // other's checkouts, and a checkout both rows knew (their root, at the
    // least) keeps the survivor's row, with the duplicate's sessions,
    // terminals and links moved onto it before the duplicate goes. The
    // projects table is rebuilt without its workspace column and with
    // repo_path UNIQUE again, as it was before 14, and the order is
    // renumbered workspace by workspace — oldest workspace first — so the
    // one list reads the way the groups did. Runs with foreign keys off
    // (see migrate()) so the DROP doesn't cascade into the children.
    "
    CREATE TEMP TABLE project_merge AS
      SELECT p.id AS dup,
        (SELECT s.id FROM projects s WHERE s.repo_path = p.repo_path
          ORDER BY s.created_at, s.id LIMIT 1) AS keep
      FROM projects p;
    DELETE FROM project_merge WHERE dup = keep;
    CREATE TEMP TABLE worktree_home AS
      SELECT w.id AS id, w.path AS path, w.created_at AS created_at,
        COALESCE(m.keep, w.project_id) AS project,
        (m.dup IS NOT NULL) AS moved
      FROM worktrees w LEFT JOIN project_merge m ON m.dup = w.project_id;
    CREATE TEMP TABLE worktree_merge AS
      SELECT h.id AS dup,
        (SELECT c.id FROM worktree_home c WHERE c.project = h.project AND c.path = h.path
          ORDER BY c.moved, c.created_at, c.id LIMIT 1) AS keep
      FROM worktree_home h WHERE h.moved;
    DELETE FROM worktree_merge WHERE dup = keep;
    UPDATE agents SET worktree_id = (SELECT keep FROM worktree_merge WHERE dup = agents.worktree_id)
      WHERE worktree_id IN (SELECT dup FROM worktree_merge);
    UPDATE terminals SET worktree_id = (SELECT keep FROM worktree_merge WHERE dup = terminals.worktree_id)
      WHERE worktree_id IN (SELECT dup FROM worktree_merge);
    UPDATE links SET worktree_id = (SELECT keep FROM worktree_merge WHERE dup = links.worktree_id)
      WHERE worktree_id IN (SELECT dup FROM worktree_merge);
    DELETE FROM worktrees WHERE id IN (SELECT dup FROM worktree_merge);
    UPDATE worktrees SET is_main = 0
      WHERE is_main = 1 AND project_id IN (SELECT dup FROM project_merge);
    UPDATE worktrees SET project_id = (SELECT keep FROM project_merge WHERE dup = worktrees.project_id)
      WHERE project_id IN (SELECT dup FROM project_merge);
    CREATE TABLE projects_new (
      id          TEXT PRIMARY KEY,
      name        TEXT NOT NULL,
      repo_path   TEXT NOT NULL UNIQUE,
      sort_order  INTEGER NOT NULL DEFAULT 0,
      created_at  INTEGER NOT NULL
    );
    INSERT INTO projects_new (id, name, repo_path, sort_order, created_at)
      SELECT p.id, p.name, p.repo_path,
        ROW_NUMBER() OVER (ORDER BY COALESCE(w.created_at, 0), p.sort_order, p.created_at, p.id) - 1,
        p.created_at
      FROM projects p LEFT JOIN workspaces w ON w.id = COALESCE(p.workspace_id, 'default')
      WHERE p.id NOT IN (SELECT dup FROM project_merge);
    DROP TABLE projects;
    ALTER TABLE projects_new RENAME TO projects;
    DROP TABLE workspaces;
    DROP TABLE temp.project_merge;
    DROP TABLE temp.worktree_home;
    DROP TABLE temp.worktree_merge;
    ",
    // 29: the usage limit a Claude session stopped on (`Agent::usage_limit`),
    // as JSON — set beside `needs_feedback` from the StopFailure hook,
    // cleared as the row leaves it. Nullable: every existing row has none,
    // and an older build reads the row as the red one it is.
    "
    ALTER TABLE agents ADD COLUMN usage_limit TEXT;
    ",
    // 30: cloud sessions are gone (20 added their column). A cloud row has
    // no local session behind it, so one left live would read as a plain
    // Claude row and boot a bare `claude` in its checkout: each is
    // archived once, stamped now, and the column is never read again.
    "
    UPDATE agents SET archived = 1,
        archived_at = CAST(strftime('%s', 'now') AS INTEGER) * 1000,
        unseen = 0
      WHERE cloud_session_id IS NOT NULL AND archived = 0;
    ",
    // 31: the Pi and Muse harnesses are gone. Their rows would otherwise
    // read back as the default kind — a bare `claude` booted in a Pi
    // session's name — so each is archived once, stamped now unless it
    // already was, and moved onto `custom` under its old name as the
    // registry id: a `harnesses` map entry of that name brings the CLI
    // back, and without one the row refuses to boot with the reason.
    "
    UPDATE agents SET custom_harness = kind, kind = 'custom',
        archived_at = CASE WHEN archived = 1 THEN archived_at
          ELSE CAST(strftime('%s', 'now') AS INTEGER) * 1000 END,
        archived = 1,
        unseen = 0
      WHERE kind IN ('pi', 'muse');
    ",
    // 32: a SETUP TERMINAL (`TerminalTab::setup`): the project's setup
    // command, run once in a worktree orion created. Its command rides
    // `run_command` as a run's does, so this tells the two apart. Every
    // existing terminal is a shell or a run.
    "
    ALTER TABLE terminals ADD COLUMN setup INTEGER NOT NULL DEFAULT 0;
    ",
    // 33: a Claude account is Claude with the account's id beside it, no
    // longer a custom harness of that id. Each row on an account
    // `claude_accounts` sets up (`temp.claude_account_ids`, seeded by
    // `migrate()` from the config the caller read) is put on `claude`,
    // its id kept in `custom_harness`, so it resumes in the same config
    // dir and everything orion does for Claude covers it. A row on an id
    // no account holds any more stays a custom row and refuses to boot
    // with the reason, as it did. A `claude` row naming anything but an
    // account (none was ever written) is made the default account's.
    "
    UPDATE agents SET kind = 'claude'
      WHERE kind = 'custom'
        AND custom_harness IN (SELECT id FROM temp.claude_account_ids);
    UPDATE agents SET custom_harness = NULL
      WHERE kind = 'claude' AND custom_harness IS NOT NULL
        AND custom_harness NOT IN (SELECT id FROM temp.claude_account_ids);
    ",
    // 34: PHONE MESSAGES — each Slack DM the phone bridge posted about a
    // waiting session, by its conversation and `ts`, so a reply in its
    // thread finds the session after a restart (`phone`). `answered` is
    // NULL while it waits, then `phone` or `orion`, by where it was
    // answered. Gone with its agent.
    "
    CREATE TABLE phone_messages (
      channel    TEXT NOT NULL,
      ts         TEXT NOT NULL,
      agent_id   TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
      kind       TEXT NOT NULL,
      blocks     TEXT NOT NULL,
      posted_at  INTEGER NOT NULL,
      answered   TEXT,
      PRIMARY KEY (channel, ts)
    );
    CREATE INDEX phone_messages_agent ON phone_messages(agent_id);
    ",
    // 35: the AUTOMATION that started a session (`Agent::automation`) —
    // `pr_fixer`, `bug_fixer` … Nullable: every existing row is one you
    // started.
    "
    ALTER TABLE agents ADD COLUMN automation TEXT;
    ",
    // 36: the WaitReason a phone message was posted about (JSON), so a
    // button that opens a modal can build it after a restart. NULL on
    // older rows and on crashes.
    "
    ALTER TABLE phone_messages ADD COLUMN reason TEXT;
    ",
    // 37: FACTORY MESSAGES — each factory card the bot posted
    // (`ClientRequest::PostFactoryCard`), by the TUI's key, so a second
    // post under that key edits the message in place and a press on it
    // finds the card after a restart (`factory`). `recipient` is the
    // Slack user it went to: besides the owner, the only one whose
    // presses count. `text` and `blocks` are what shows, for rewriting it
    // after a modal's submit; `image` the picture last uploaded into its
    // thread. Tied to no agent.
    "
    CREATE TABLE factory_messages (
      key         TEXT PRIMARY KEY,
      channel     TEXT NOT NULL,
      ts          TEXT NOT NULL,
      recipient   TEXT NOT NULL,
      created_at  INTEGER NOT NULL,
      text        TEXT NOT NULL DEFAULT '',
      blocks      TEXT NOT NULL DEFAULT '[]',
      image       TEXT
    );
    CREATE INDEX factory_messages_at ON factory_messages(channel, ts);
    ",
    // 38: when a factory message was last posted or edited, so one
    // nothing has touched in a week is pruned ([`FACTORY_MESSAGES_KEEP_MS`]).
    // 0 on the rows before it: their `created_at` stands in.
    "
    ALTER TABLE factory_messages ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0;
    ",
    // 39: FACTORY CARDS HELD — an owner's factory card posted while they
    // were at the desk, kept here instead of going to Slack (`factory`):
    // orion shows it, and it goes to Slack once, if it is still open,
    // when they go away. `card` is the whole `FactoryCard` as JSON.
    "
    CREATE TABLE factory_held (
      key         TEXT PRIMARY KEY,
      card        TEXT NOT NULL,
      created_at  INTEGER NOT NULL
    );
    ",
    // 40: STACK STATUS. `terminals.run_wanted`: a RUN TERMINAL's run was
    // started and not stopped (1) or a stop was asked for (0), so a run
    // the daemon's end cut off — an upgrade's restart, a crash — is
    // started again at boot, and a stop it cut off is finished. NULL on
    // rows from before: nothing is known of them, so boot only drops the
    // row. `worktrees.known_ports`: the ports the checkout's runs have
    // served, comma-separated, most recent first — how a stack started
    // outside orion is recognised.
    "
    ALTER TABLE terminals ADD COLUMN run_wanted INTEGER;
    ALTER TABLE worktrees ADD COLUMN known_ports TEXT;
    ",
    // 41: SLACK INBOX — every Slack message event the bridge heard or
    // caught up on from history (`slack::catch_up`), as the event's JSON,
    // so a TUI that wasn't listening gets them (`ClientRequest::
    // SlackBacklog`). `ts_num` is `ts` as a number, to order and compare.
    // `slack_listened` is when the socket was last known open: the gap
    // since is what a catch-up reads from history.
    "
    CREATE TABLE slack_inbox (
      channel      TEXT NOT NULL,
      ts           TEXT NOT NULL,
      ts_num       REAL NOT NULL,
      user         TEXT,
      thread_ts    TEXT,
      event        TEXT NOT NULL,
      received_at  INTEGER NOT NULL,
      PRIMARY KEY (channel, ts)
    );
    CREATE INDEX slack_inbox_ts ON slack_inbox(ts_num);
    CREATE TABLE slack_listened (
      id     INTEGER PRIMARY KEY CHECK (id = 1),
      at_ms  INTEGER NOT NULL
    );
    ",
    // 42: CHECK-IN THREADS — the Slack threads in the phone's DM that the
    // CHECK-IN AGENT answers (`checkin`): a DM you sent it, by its `ts`,
    // or a phone message about session `agent_id` you replied to in
    // words. A reply in one goes to the check-in agent. Pruned after a
    // week ([`CHECKIN_THREADS_KEEP_MS`]).
    "
    CREATE TABLE checkin_threads (
      thread_ts   TEXT PRIMARY KEY,
      agent_id    TEXT,
      created_at  INTEGER NOT NULL
    );
    ",
];

/// How long a CHECK-IN THREAD is remembered.
pub const CHECKIN_THREADS_KEEP_MS: i64 = 7 * 24 * 60 * 60 * 1000;

fn phone_kind_str(kind: orion_core::away::PhoneKind) -> &'static str {
    use orion_core::away::PhoneKind;
    match kind {
        PhoneKind::Question => "question",
        PhoneKind::Plan => "plan",
        PhoneKind::Crash => "crash",
        PhoneKind::Done => "done",
    }
}

fn parse_phone_kind(text: &str) -> orion_core::away::PhoneKind {
    use orion_core::away::PhoneKind;
    match text {
        "plan" => PhoneKind::Plan,
        "crash" => PhoneKind::Crash,
        "done" => PhoneKind::Done,
        _ => PhoneKind::Question,
    }
}

pub struct Store {
    conn: Mutex<Connection>,
}

pub type TreeRows = (Vec<Project>, Vec<Worktree>, Vec<Agent>, Vec<TerminalTab>);

/// [`Store::skip_lookup`]: the live sessions named as the target, every
/// live session, every project's repository, every linked worktree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkipLookup {
    pub named: Vec<String>,
    pub live: Vec<String>,
    /// `(project id, repository)`.
    pub projects: Vec<(String, PathBuf)>,
    /// `(worktree id, project id, branch, path)`.
    pub worktrees: Vec<(String, String, String, PathBuf)>,
}

/// How long a pull request's read mark outlives the last time it was read
/// ([`Store::prune_pr_seen`]). Long, because losing one is not free: a
/// pull request still open then, with comments on it, reads as unread once
/// more. Half a year leaves that to the pull requests nobody has opened
/// since, while the table stops at the ones a person could still be
/// following rather than every one ever read.
const PR_SEEN_KEEP_MS: i64 = 180 * 24 * 60 * 60 * 1000;

/// How long a Slack message is kept in the inbox ([`Store::prune_slack_inbox`]):
/// long enough for a TUI closed over a long weekend to catch up, and for
/// the catch-up to know the conversations and threads that were live.
pub const SLACK_INBOX_KEEP_MS: i64 = 14 * orion_core::clock::DAY_MS;

/// The most messages one backlog sends a TUI.
pub const SLACK_BACKLOG_MAX: usize = 2000;

/// How long a factory message nothing has posted or edited is kept
/// ([`Store::prune_factory_messages`]): as long as the TUI keeps a card
/// that is done with.
pub const FACTORY_MESSAGES_KEEP_MS: i64 = 7 * orion_core::clock::DAY_MS;

impl Store {
    /// Open (or create) the store at `path` and bring it up to date.
    /// `claude_accounts` is every Claude account id `claude_accounts` in
    /// config.json sets up: what migration 33 puts their rows on.
    pub fn open(path: &Path, claude_accounts: &[String]) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate(claude_accounts)?;
        // Once per DAEMON start: the read marks nobody has moved in half a
        // year go. Best effort — a prune that failed is a few rows kept.
        if let Err(err) = store.prune_pr_seen(now_ms() - PR_SEEN_KEEP_MS) {
            tracing::warn!("pull-request read marks not pruned: {err:#}");
        }
        if let Err(err) = store.prune_factory_messages(now_ms() - FACTORY_MESSAGES_KEEP_MS) {
            tracing::warn!("factory messages not pruned: {err:#}");
        }
        if let Err(err) = store.prune_slack_inbox(now_ms() - SLACK_INBOX_KEEP_MS) {
            tracing::warn!("slack inbox not pruned: {err:#}");
        }
        Ok(store)
    }

    /// The account session `id` runs on — the registry id its harness goes
    /// by (`claude`, `claude-work`, `codex`) — read straight from the
    /// database at `path`, for `orion open-link` inside the session: no
    /// daemon round trip, and nothing written. Opened read-only and never
    /// migrated. None for a session the database doesn't have.
    pub fn agent_account(path: &Path, id: &str) -> Result<Option<String>> {
        use rusqlite::{OpenFlags, OptionalExtension as _};
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(1))?;
        let row = conn
            .query_row(
                "SELECT kind, custom_harness FROM agents WHERE id = ?1",
                params![id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        Ok(row.map(|(kind, custom)| {
            orion_core::harness::registry_id(parse_agent_kind(&kind), custom.as_deref()).to_string()
        }))
    }

    /// What `orion factory skip` needs of the database at `path`, read
    /// straight from it: read-only, never migrated.
    pub fn skip_lookup(path: &Path, name: &str) -> Result<SkipLookup> {
        use rusqlite::OpenFlags;
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(1))?;
        let named = conn
            .prepare("SELECT id FROM agents WHERE archived = 0 AND lower(name) = lower(?1)")?
            .query_map(params![name.trim()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let live = conn
            .prepare("SELECT id FROM agents WHERE archived = 0")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let projects = conn
            .prepare("SELECT id, repo_path FROM projects")?
            .query_map([], |r| {
                Ok((r.get(0)?, PathBuf::from(r.get::<_, String>(1)?)))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let worktrees = conn
            .prepare("SELECT id, project_id, branch, path FROM worktrees WHERE is_main = 0")?
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    PathBuf::from(r.get::<_, String>(3)?),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(SkipLookup {
            named,
            live,
            projects,
            worktrees,
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate(&[])?;
        Ok(store)
    }

    fn migrate(&self, claude_accounts: &[String]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        // What migration 33 reads, which only the config knows: the ids
        // of the Claude accounts set up. Gone again with the window.
        conn.execute_batch("CREATE TEMP TABLE claude_account_ids (id TEXT PRIMARY KEY);")?;
        for id in claude_accounts {
            conn.execute(
                "INSERT OR IGNORE INTO temp.claude_account_ids (id) VALUES (?1)",
                params![id],
            )?;
        }
        // Rebuild-style migrations DROP a parent table (14 rebuilds
        // projects); with enforcement on, the DROP's implicit delete would
        // cascade into every child table. Standard SQLite rebuild procedure:
        // foreign keys off for the migration window, back on after. (On a
        // migration error the connection is abandoned with Store::open's
        // failure, so the early return never leaks a live FK-off handle.)
        conn.pragma_update(None, "foreign_keys", "OFF")?;
        for (i, migration) in MIGRATIONS.iter().enumerate().skip(version as usize) {
            conn.execute_batch(&format!(
                "BEGIN; {migration}; PRAGMA user_version = {}; COMMIT;",
                i + 1
            ))
            .with_context(|| format!("migration {}", i + 1))?;
        }
        conn.execute_batch("DROP TABLE temp.claude_account_ids;")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(())
    }

    /// `DELETE FROM <table> WHERE id = ?1` — every entity delete is exactly
    /// this one statement, the schema's cascades taking the children with
    /// the row.
    fn delete_by_id(&self, table: &'static str, id: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute(&format!("DELETE FROM {table} WHERE id = ?1"), params![id])?;
        Ok(())
    }

    // ---- projects ----

    pub fn insert_project(&self, p: &Project) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO projects (id, name, repo_path, sort_order, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![p.id.as_str(), p.name, p.repo_path.to_string_lossy(), p.sort_order, now_ms()],
        )?;
        Ok(())
    }

    /// Sort slot for a newly added project: after everything else.
    pub fn next_project_sort_order(&self) -> Result<i64> {
        Ok(self.conn.lock().unwrap().query_row(
            "SELECT COALESCE(MAX(sort_order) + 1, 0) FROM projects",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn rename_project(&self, id: &ProjectId, name: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE projects SET name = ?2 WHERE id = ?1",
            params![id.as_str(), name],
        )?;
        Ok(())
    }

    pub fn delete_project(&self, id: &ProjectId) -> Result<()> {
        self.delete_by_id("projects", id.as_str())
    }

    /// The project row registered for the repo at `path`, if any — one
    /// repo is one project (`repo_path` is UNIQUE).
    pub fn project_by_path(&self, path: &Path) -> Result<Option<ProjectId>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id FROM projects WHERE repo_path = ?1")?;
        let mut rows = stmt.query(params![path.to_string_lossy()])?;
        Ok(rows
            .next()?
            .map(|r| r.get::<_, String>(0))
            .transpose()?
            .map(ProjectId))
    }

    // ---- worktrees ----

    pub fn insert_worktree(&self, w: &Worktree) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO worktrees (id, project_id, path, branch, is_main, sort_order, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                w.id.as_str(),
                w.project_id.as_str(),
                w.path.to_string_lossy(),
                w.branch,
                w.is_main as i64,
                w.sort_order,
                now_ms()
            ],
        )?;
        Ok(())
    }

    pub fn delete_worktree(&self, id: &WorktreeId) -> Result<()> {
        self.delete_by_id("worktrees", id.as_str())
    }

    pub fn update_worktree_branch(&self, id: &WorktreeId, branch: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE worktrees SET branch = ?2 WHERE id = ?1",
            params![id.as_str(), branch],
        )?;
        Ok(())
    }

    /// A checkout moved on disk (`relocate`): the row keeps its id, so its
    /// sessions, terminals and links stay on it.
    pub fn update_worktree_path(&self, id: &WorktreeId, path: &Path) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE worktrees SET path = ?2 WHERE id = ?1",
            params![id.as_str(), path.to_string_lossy()],
        )?;
        Ok(())
    }

    /// Everything standing on worktree `from` — sessions, terminals,
    /// links — moves onto `to`, in one transaction: what folds two rows
    /// for one MOVED CHECKOUT into one without losing either's children.
    pub fn move_worktree_children(&self, from: &WorktreeId, to: &WorktreeId) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        for table in ["agents", "terminals", "links"] {
            tx.execute(
                &format!("UPDATE {table} SET worktree_id = ?2 WHERE worktree_id = ?1"),
                params![from.as_str(), to.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// A project rooted at a checkout that moved on disk (`relocate`).
    pub fn update_project_repo_path(&self, id: &ProjectId, path: &Path) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE projects SET repo_path = ?2 WHERE id = ?1",
            params![id.as_str(), path.to_string_lossy()],
        )?;
        Ok(())
    }

    /// Root-ness is derived from git's own checkout list on every reconcile
    /// rather than frozen at insert time, so it needs to be writable.
    pub fn set_worktree_main(&self, id: &WorktreeId, is_main: bool) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE worktrees SET is_main = ?2 WHERE id = ?1",
            params![id.as_str(), is_main as i64],
        )?;
        Ok(())
    }

    // ---- agents ----

    pub fn insert_agent(&self, a: &Agent) -> Result<()> {
        self.insert_agent_with_launch_context(a, false, None)
    }

    /// `auto_title` marks the row as awaiting one agent-driven title
    /// (`orion rename` from inside the CLI). The flag is store-internal:
    /// clients never see it, they only observe the eventual rename.
    pub fn insert_agent_with_auto_title(&self, a: &Agent, auto_title: bool) -> Result<()> {
        self.insert_agent_with_launch_context(a, auto_title, None)
    }

    /// Persist an AGENT plus the launch context that must be rebuilt on
    /// every process spawn. `pr_url` is intentionally not part of the
    /// shared Agent entity: it constrains the CLI's launch, not row
    /// display. (The `issue_url` column, an ISSUE SESSION's, is left in
    /// place and unused.)
    pub fn insert_agent_with_launch_context(
        &self,
        a: &Agent,
        auto_title: bool,
        pr_url: Option<&str>,
    ) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO agents (id, worktree_id, name, status, archived, archived_at, kind, claude_session_id, sort_order, created_at, status_changed_at, model, effort, auto_title_pending, unseen, pr_url, custom_harness, automation)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                a.id.as_str(),
                a.worktree_id.as_str(),
                a.name,
                a.status.as_str(),
                a.archived as i64,
                a.archived_at,
                a.kind.as_str(),
                a.session_id,
                a.sort_order,
                now_ms(),
                a.status_changed_at,
                a.model,
                a.effort,
                auto_title as i64,
                a.unseen as i64,
                pr_url,
                a.custom_harness,
                a.automation,
            ],
        )?;
        Ok(())
    }

    /// PR launch context for an AGENT, or None for an ordinary/pre-existing
    /// row. A missing row also returns None; the spawn path has already
    /// resolved the Agent itself before asking for this adjunct.
    pub fn agent_pr_url(&self, id: &AgentId) -> Result<Option<String>> {
        self.agent_text_column(id, "pr_url")
    }

    fn agent_text_column(&self, id: &AgentId, column: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!("SELECT {column} FROM agents WHERE id = ?1"))?;
        let mut rows = stmt.query(params![id.as_str()])?;
        match rows.next()? {
            Some(row) => Ok(row.get(0)?),
            None => Ok(None),
        }
    }

    /// User rename: always applies, and retires any pending auto-title so a
    /// late agent attempt can't clobber the user's choice.
    pub fn rename_agent(&self, id: &AgentId, name: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE agents SET name = ?2, auto_title_pending = 0 WHERE id = ?1",
            params![id.as_str(), name],
        )?;
        Ok(())
    }

    /// Agent rename: applies only while the auto-title is still pending
    /// (single atomic conditional update — concurrent attempts can't both
    /// win). Returns whether the rename was applied.
    pub fn rename_agent_if_auto_pending(&self, id: &AgentId, name: &str) -> Result<bool> {
        let changed = self.conn.lock().unwrap().execute(
            "UPDATE agents SET name = ?2, auto_title_pending = 0 WHERE id = ?1 AND auto_title_pending = 1",
            params![id.as_str(), name],
        )?;
        Ok(changed == 1)
    }

    /// Whether the session still awaits its agent-driven auto-title (drives
    /// the hook server's decision to inject the titling instruction).
    pub fn agent_auto_title_pending(&self, id: &AgentId) -> Result<bool> {
        let pending: Option<i64> = self
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT auto_title_pending FROM agents WHERE id = ?1",
                params![id.as_str()],
                |r| r.get(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })?;
        Ok(pending == Some(1))
    }

    /// The title last seen from (or pushed into) Claude for this session;
    /// `None` until the CLAUDE TITLE SYNC has run once.
    /// Append one prompt to the row's RECENT PROMPTS, keeping only the
    /// newest [`RECENT_PROMPTS_KEPT`]. Returns whether a row was there to
    /// take it.
    pub fn push_prompt(&self, id: &AgentId, entry: &PromptEntry) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT recent_prompts FROM agents WHERE id = ?1")?;
        let mut rows = stmt.query(params![id.as_str()])?;
        let Some(row) = rows.next()? else {
            return Ok(false);
        };
        let mut prompts = parse_prompts(row.get::<_, Option<String>>(0)?.as_deref());
        drop(rows);
        drop(stmt);
        prompts.push(entry.clone());
        if prompts.len() > RECENT_PROMPTS_KEPT {
            prompts.drain(..prompts.len() - RECENT_PROMPTS_KEPT);
        }
        let json = serde_json::to_string(&prompts)?;
        conn.execute(
            "UPDATE agents SET recent_prompts = ?2 WHERE id = ?1",
            params![id.as_str(), json],
        )?;
        Ok(true)
    }

    pub fn agent_claude_title(&self, id: &AgentId) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT claude_title FROM agents WHERE id = ?1")?;
        let mut rows = stmt.query(params![id.as_str()])?;
        match rows.next()? {
            Some(row) => Ok(row.get(0)?),
            None => Ok(None),
        }
    }

    /// Claude's own title for the session, as just read from disk: when it
    /// is not the one last seen from Claude, the row takes it as a user
    /// rename (retiring any pending auto-title) and remembers it. The
    /// comparison is deliberately against `claude_title`, not `name`, so a
    /// name the user set in orion since is never undone by re-reading
    /// Claude's older title. Returns whether anything changed.
    pub fn adopt_claude_title(&self, id: &AgentId, title: &str) -> Result<bool> {
        let changed = self.conn.lock().unwrap().execute(
            "UPDATE agents SET name = ?2, claude_title = ?2, auto_title_pending = 0 \
             WHERE id = ?1 AND (claude_title IS NULL OR claude_title != ?2)",
            params![id.as_str(), title],
        )?;
        Ok(changed == 1)
    }

    /// Everything the hook reply needs to decide whether to push the row's
    /// name into Claude (`TitleState::to_push`); `None` for an unknown id.
    pub fn agent_title_state(&self, id: &AgentId) -> Result<Option<TitleState>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT name, claude_title, auto_title_pending, kind, custom_harness FROM agents WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id.as_str()])?;
        match rows.next()? {
            Some(row) => Ok(Some(TitleState {
                name: row.get(0)?,
                claude_title: row.get(1)?,
                auto_title_pending: row.get::<_, i64>(2)? != 0,
                kind: parse_agent_kind(&row.get::<_, String>(3)?),
                custom_harness: row.get(4)?,
            })),
            None => Ok(None),
        }
    }

    pub fn set_agent_worktree(&self, id: &AgentId, worktree_id: &WorktreeId) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE agents SET worktree_id = ?2 WHERE id = ?1",
            params![id.as_str(), worktree_id.as_str()],
        )?;
        Ok(())
    }

    pub fn set_agent_archived(&self, id: &AgentId, archived: bool) -> Result<()> {
        // Stamp the archive time (cleared on unarchive) so the TUI can
        // order the ARCHIVED group newest-first.
        let archived_at = if archived { now_ms() } else { 0 };
        // An archived row is out of sight by definition: nothing left to
        // go and read, so its unseen-finish flag goes with it.
        self.conn.lock().unwrap().execute(
            "UPDATE agents SET archived = ?2, archived_at = ?3,
                    unseen = CASE WHEN ?2 THEN 0 ELSE unseen END
             WHERE id = ?1",
            params![id.as_str(), archived as i64, archived_at],
        )?;
        Ok(())
    }

    /// Returns the epoch-ms stamp written to `status_changed_at` and the
    /// row's `unseen` flag after the change, so the caller can broadcast
    /// exactly what it persisted.
    ///
    /// The flag is maintained here, atomically with the status it
    /// qualifies: a live turn (running or needs-feedback) landing on
    /// `finished` raises it — that is the yellow-to-green flip nobody may
    /// have been watching — staying on `finished` keeps it, and leaving
    /// `finished` (a new prompt, a restart, a disconnect) drops it, since
    /// there is no finished turn left to read. Archived rows never raise
    /// it: they are out of sight already.
    pub fn set_agent_status(&self, id: &AgentId, status: AgentStatus) -> Result<(i64, bool)> {
        let stamp = now_ms();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE agents SET status = ?2, status_changed_at = ?3,
                    unseen = CASE
                      WHEN ?2 = 'finished' THEN
                        CASE WHEN status IN ('running', 'needs_feedback') AND archived = 0
                             THEN 1 ELSE unseen END
                      ELSE 0
                    END
             WHERE id = ?1",
            params![id.as_str(), status.as_str(), stamp],
        )?;
        let unseen: i64 = conn
            .query_row(
                "SELECT unseen FROM agents WHERE id = ?1",
                params![id.as_str()],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok((stamp, unseen != 0))
    }

    /// The agent's session is on screen: drop its unseen-finish flag.
    /// Returns whether the flag was actually set, so the caller can skip
    /// broadcasting a row that didn't change.
    pub fn mark_agent_seen(&self, id: &AgentId) -> Result<bool> {
        let changed = self.conn.lock().unwrap().execute(
            "UPDATE agents SET unseen = 0 WHERE id = ?1 AND unseen = 1",
            params![id.as_str()],
        )?;
        Ok(changed > 0)
    }

    pub fn set_agent_session_id(&self, id: &AgentId, session_id: Option<&str>) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE agents SET claude_session_id = ?2 WHERE id = ?1",
            params![id.as_str(), session_id],
        )?;
        Ok(())
    }

    pub fn set_agent_model(&self, id: &AgentId, model: Option<&str>) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE agents SET model = ?2 WHERE id = ?1",
            params![id.as_str(), model],
        )?;
        Ok(())
    }

    /// Record the usage limit the session stopped on, or clear it. Returns
    /// whether the row changed, so the caller broadcasts only a real flip
    /// — clearing a row with nothing recorded writes nothing.
    pub fn set_agent_usage_limit(&self, id: &AgentId, limit: Option<&UsageLimit>) -> Result<bool> {
        let json = limit.map(serde_json::to_string).transpose()?;
        let changed = self.conn.lock().unwrap().execute(
            "UPDATE agents SET usage_limit = ?2 WHERE id = ?1 AND usage_limit IS NOT ?2",
            params![id.as_str(), json],
        )?;
        Ok(changed > 0)
    }

    /// Put the row on another harness — **Continue on** — with the model
    /// and effort it launches with there. Name, worktree, session id and
    /// launch context stay as they are.
    pub fn set_agent_harness(
        &self,
        id: &AgentId,
        kind: AgentKind,
        custom_harness: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE agents SET kind = ?2, custom_harness = ?3, model = ?4, effort = ?5 WHERE id = ?1",
            params![id.as_str(), kind.as_str(), custom_harness, model, effort],
        )?;
        Ok(())
    }

    pub fn delete_agent(&self, id: &AgentId) -> Result<()> {
        self.delete_by_id("agents", id.as_str())
    }

    /// Boot sweep: agents whose PTYs died with the previous daemon.
    pub fn sweep_disconnected(&self) -> Result<Vec<AgentId>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT id FROM agents WHERE status IN ('running', 'needs_feedback')")?;
        let ids: Vec<AgentId> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(|r| r.ok())
            .map(AgentId)
            .collect();
        drop(stmt);
        // A usage limit is the reason a row is red, and a disconnected row
        // is not: it goes with the status (the CLI's own wait for the
        // reset died with it too).
        conn.execute(
            "UPDATE agents SET status = 'disconnected', status_changed_at = ?1, usage_limit = NULL WHERE status IN ('running', 'needs_feedback')",
            params![now_ms()],
        )?;
        Ok(ids)
    }

    // ---- terminals ----

    pub fn insert_terminal(&self, t: &TerminalTab) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO terminals (id, worktree_id, name, sort_order, created_at, run_command, setup) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![t.id.as_str(), t.worktree_id.as_str(), t.name, t.sort_order, now_ms(), t.run_command, t.setup],
        )?;
        Ok(())
    }

    pub fn rename_terminal(&self, id: &TerminalId, name: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE terminals SET name = ?2 WHERE id = ?1",
            params![id.as_str(), name],
        )?;
        Ok(())
    }

    pub fn delete_terminal(&self, id: &TerminalId) -> Result<()> {
        self.delete_by_id("terminals", id.as_str())
    }

    /// Record whether RUN TERMINAL `id`'s run is wanted up (`run_wanted`,
    /// migration 40): set as it starts, cleared as a stop is asked for.
    pub fn set_run_wanted(&self, id: &TerminalId, wanted: bool) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE terminals SET run_wanted = ?2 WHERE id = ?1",
            params![id.as_str(), wanted],
        )?;
        Ok(())
    }

    /// Every RUN TERMINAL with whether its run is wanted up — None for a
    /// row from before that was recorded: what boot reads to start again
    /// the runs a restart cut off.
    pub fn run_terminals_wanted(&self) -> Result<Vec<(TerminalTab, Option<bool>)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TERMINAL_COLUMNS}, run_wanted FROM terminals WHERE run_command IS NOT NULL AND setup = 0 ORDER BY created_at"
        ))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((row_to_terminal(r)?, r.get::<_, Option<bool>>(6)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The ports worktree `id`'s runs have served, most recent first.
    pub fn known_ports(&self, id: &WorktreeId) -> Result<Vec<u16>> {
        let text: Option<String> = self
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT known_ports FROM worktrees WHERE id = ?1",
                params![id.as_str()],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(parse_ports(text.as_deref()))
    }

    pub fn set_known_ports(&self, id: &WorktreeId, ports: &[u16]) -> Result<()> {
        let text = ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        self.conn.lock().unwrap().execute(
            "UPDATE worktrees SET known_ports = ?2 WHERE id = ?1",
            params![id.as_str(), text],
        )?;
        Ok(())
    }

    /// Point a RUN TERMINAL at the command it runs next: the project's run
    /// command is read fresh at every start, so a restart picks up an
    /// edited one.
    pub fn set_terminal_run_command(&self, id: &TerminalId, command: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE terminals SET run_command = ?2 WHERE id = ?1",
            params![id.as_str(), command],
        )?;
        Ok(())
    }

    // ---- links ----

    /// Test seeding only: nothing creates a link any more (the request
    /// that did is gone), but rows older databases hold are still read,
    /// edited and deleted.
    #[cfg(test)]
    pub fn insert_link(&self, l: &Link) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO links (id, worktree_id, url, sort_order, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                l.id.as_str(),
                l.worktree_id.as_str(),
                l.url,
                l.sort_order,
                now_ms()
            ],
        )?;
        Ok(())
    }

    /// Sort slot for a new link: after everything else on its worktree.
    #[cfg(test)]
    pub fn next_link_sort_order(&self, worktree_id: &WorktreeId) -> Result<i64> {
        Ok(self.conn.lock().unwrap().query_row(
            "SELECT COALESCE(MAX(sort_order) + 1, 0) FROM links WHERE worktree_id = ?1",
            params![worktree_id.as_str()],
            |r| r.get(0),
        )?)
    }

    pub fn set_link_url(&self, id: &LinkId, url: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE links SET url = ?2 WHERE id = ?1",
            params![id.as_str(), url],
        )?;
        Ok(())
    }

    pub fn delete_link(&self, id: &LinkId) -> Result<()> {
        self.delete_by_id("links", id.as_str())
    }

    pub fn get_link(&self, id: &LinkId) -> Result<Option<Link>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!("SELECT {LINK_COLUMNS} FROM links WHERE id = ?1"))?;
        let mut rows = stmt.query(params![id.as_str()])?;
        Ok(rows.next()?.map(row_to_link).transpose()?)
    }

    /// Every link, in per-worktree list order.
    pub fn load_links(&self) -> Result<Vec<Link>> {
        let conn = self.conn.lock().unwrap();
        let links = conn
            .prepare(&format!(
                "SELECT {LINK_COLUMNS} FROM links ORDER BY worktree_id, sort_order, created_at"
            ))?
            .query_map([], row_to_link)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(links)
    }

    // ---- pull-request read marks ----

    /// Remember that this pull request's conversation has been read up to
    /// `marker`. Idempotent, and an empty marker is a real answer: it says
    /// the PR was opened while nobody had posted on it yet.
    pub fn mark_pr_seen(&self, url: &str, marker: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO pr_seen (url, marker, seen_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(url) DO UPDATE SET marker = excluded.marker, seen_at = excluded.seen_at",
            params![url, marker, now_ms()],
        )?;
        Ok(())
    }

    /// Forget the read marks last moved before `before` (unix ms):
    /// reading a pull request again stamps its mark anew
    /// ([`mark_pr_seen`](Self::mark_pr_seen)), so what goes is what nobody
    /// has opened since. How many went.
    pub fn prune_pr_seen(&self, before: i64) -> Result<usize> {
        let gone = self
            .conn
            .lock()
            .unwrap()
            .execute("DELETE FROM pr_seen WHERE seen_at < ?1", params![before])?;
        Ok(gone)
    }

    pub fn load_pr_seen(&self) -> Result<Vec<PrSeen>> {
        let conn = self.conn.lock().unwrap();
        let seen = conn
            .prepare("SELECT url, marker FROM pr_seen")?
            .query_map([], |r| {
                Ok(PrSeen {
                    url: r.get(0)?,
                    marker: r.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(seen)
    }

    // ---- check-in threads ----

    /// Remember Slack thread `ts` as one the CHECK-IN AGENT answers, about
    /// session `agent` when it is a phone message's. A thread already
    /// known keeps the session it was about unless one is given now.
    pub fn insert_checkin_thread(&self, ts: &str, agent: Option<&AgentId>) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO checkin_threads (thread_ts, agent_id, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(thread_ts) DO UPDATE SET
               agent_id = COALESCE(excluded.agent_id, checkin_threads.agent_id)",
            params![
                ts,
                agent.map(|a| a.as_str().to_string()),
                orion_core::clock::now_ms()
            ],
        )?;
        Ok(())
    }

    /// Whether `ts` is a CHECK-IN THREAD: `Some(agent)` when it is, the
    /// session it is about when it is one.
    pub fn checkin_thread(&self, ts: &str) -> Result<Option<Option<AgentId>>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT agent_id FROM checkin_threads WHERE thread_ts = ?1",
                params![ts],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?;
        Ok(row.map(|agent| agent.map(AgentId)))
    }

    /// Forget the CHECK-IN THREADS made before `before_ms`.
    pub fn prune_checkin_threads(&self, before_ms: i64) -> Result<usize> {
        Ok(self.conn.lock().unwrap().execute(
            "DELETE FROM checkin_threads WHERE created_at < ?1",
            params![before_ms],
        )?)
    }

    // ---- phone messages ----

    pub fn insert_phone_message(&self, m: &crate::phone::PhoneMessage) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT OR REPLACE INTO phone_messages
               (channel, ts, agent_id, kind, blocks, posted_at, answered, reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
            params![
                m.channel,
                m.ts,
                m.agent.as_str(),
                phone_kind_str(m.kind),
                m.blocks,
                now_ms(),
                m.reason
                    .as_ref()
                    .and_then(|r| serde_json::to_string(r).ok()),
            ],
        )?;
        Ok(())
    }

    /// The phone message `ts` in `channel`, and whether it still waits.
    pub fn phone_message(
        &self,
        channel: &str,
        ts: &str,
    ) -> Result<Option<(crate::phone::PhoneMessage, bool)>> {
        self.phone_messages_where("channel = ?1 AND ts = ?2", params![channel, ts])
            .map(|mut found| found.pop())
    }

    /// How the phone message `ts` in `channel` was closed (`phone`,
    /// `orion`, `moved`, `resent`), None while open; None too when there
    /// is no such message.
    pub fn phone_message_answered(&self, channel: &str, ts: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT answered FROM phone_messages WHERE channel = ?1 AND ts = ?2",
                params![channel, ts],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Every phone message in `channel` still waiting for an answer, the
    /// oldest first.
    pub fn open_phone_messages_in(&self, channel: &str) -> Result<Vec<crate::phone::PhoneMessage>> {
        Ok(self
            .phone_messages_where(
                "channel = ?1 AND answered IS NULL ORDER BY posted_at, ts",
                params![channel],
            )?
            .into_iter()
            .map(|(m, _)| m)
            .collect())
    }

    /// Agent `id`'s phone messages still waiting for an answer.
    pub fn open_phone_messages(&self, id: &AgentId) -> Result<Vec<crate::phone::PhoneMessage>> {
        Ok(self
            .phone_messages_where("agent_id = ?1 AND answered IS NULL", params![id.as_str()])?
            .into_iter()
            .map(|(m, _)| m)
            .collect())
    }

    /// Sessions waiting on you that no phone message is about yet: red,
    /// not archived, with no message of theirs still open and none posted
    /// since they turned red — one closed "answered in Orion" while still
    /// red doesn't count: the session opened a newer dialog at the desk.
    /// Nor does one closed as moved on or re-sent below: its replacement
    /// covers the wait once it is up, and when posting that failed the
    /// wait is still unsent. Oldest wait first.
    pub fn unsent_waiting_agents(&self) -> Result<Vec<Agent>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {AGENT_COLUMNS} FROM agents a
              WHERE status = 'needs_feedback' AND archived = 0
                AND NOT EXISTS (
                  SELECT 1 FROM phone_messages p
                   WHERE p.agent_id = a.id
                     AND (p.answered IS NULL
                          OR (p.posted_at >= a.status_changed_at AND p.answered = '{phone}')))
              ORDER BY status_changed_at, id",
            phone = crate::phone::ANSWERED_BY_PHONE
        ))?;
        let rows = stmt.query_map([], row_to_agent)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Mark a phone message answered — `phone`, `orion`, or closed as
    /// `moved` on or `resent` (`phone::Close`) — or, None,
    /// waiting again (an answer that did not go in).
    pub fn set_phone_answered(&self, channel: &str, ts: &str, by: Option<&str>) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE phone_messages SET answered = ?3 WHERE channel = ?1 AND ts = ?2",
            params![channel, ts, by],
        )?;
        Ok(())
    }

    fn phone_messages_where(
        &self,
        filter: &str,
        args: impl rusqlite::Params,
    ) -> Result<Vec<(crate::phone::PhoneMessage, bool)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT channel, ts, agent_id, kind, blocks, answered, reason
               FROM phone_messages WHERE {filter}"
        ))?;
        let rows = stmt.query_map(args, |r| {
            let kind: String = r.get(3)?;
            let answered: Option<String> = r.get(5)?;
            let reason: Option<String> = r.get(6)?;
            Ok((
                crate::phone::PhoneMessage {
                    channel: r.get(0)?,
                    ts: r.get(1)?,
                    agent: AgentId(r.get(2)?),
                    kind: parse_phone_kind(&kind),
                    blocks: r.get(4)?,
                    reason: reason.and_then(|r| serde_json::from_str(&r).ok()),
                },
                answered.is_none(),
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- slack inbox ----

    /// Keep the message event `event` (one with a `channel` and a `ts`):
    /// whether it was new.
    pub fn insert_slack_message(&self, event: &serde_json::Value) -> Result<bool> {
        let (Some(channel), Some(ts)) = (event["channel"].as_str(), event["ts"].as_str()) else {
            return Ok(false);
        };
        let ts_num: f64 = ts.parse().unwrap_or(0.0);
        Ok(self.conn.lock().unwrap().execute(
            "INSERT OR IGNORE INTO slack_inbox
               (channel, ts, ts_num, user, thread_ts, event, received_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                channel,
                ts,
                ts_num,
                event["user"].as_str(),
                event["thread_ts"].as_str(),
                event.to_string(),
                now_ms(),
            ],
        )? > 0)
    }

    /// The kept message events newer than Slack `ts` `since` (all, when
    /// None), oldest first, at most [`SLACK_BACKLOG_MAX`].
    pub fn slack_messages_since(&self, since: Option<&str>) -> Result<Vec<serde_json::Value>> {
        let since: f64 = since.and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT event FROM (
               SELECT event, ts_num FROM slack_inbox WHERE ts_num > ?1
                ORDER BY ts_num DESC LIMIT ?2)
             ORDER BY ts_num",
        )?;
        let rows = stmt.query_map(params![since, SLACK_BACKLOG_MAX as i64], |r| {
            r.get::<_, String>(0)
        })?;
        Ok(rows
            .filter_map(|r| r.ok())
            .filter_map(|e| serde_json::from_str(&e).ok())
            .collect())
    }

    /// The conversations a message was kept from since Slack `ts` `since`,
    /// with their `channel_type`, the most recently active first.
    pub fn slack_channels_since(&self, since: f64) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT channel, json_extract(event, '$.channel_type'), max(ts_num) AS last
               FROM slack_inbox WHERE ts_num > ?1
              GROUP BY channel ORDER BY last DESC",
        )?;
        let rows = stmt.query_map(params![since], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The threads `user` posted in since Slack `ts` `since`, as
    /// `(channel, thread ts)`, the most recently active first.
    pub fn slack_threads_of(&self, user: &str, since: f64) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT channel, thread_ts, max(ts_num) AS last FROM slack_inbox
              WHERE user = ?1 AND thread_ts IS NOT NULL AND ts_num > ?2
              GROUP BY channel, thread_ts ORDER BY last DESC",
        )?;
        let rows = stmt.query_map(params![user, since], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Forget the kept messages said before `before` (epoch ms).
    pub fn prune_slack_inbox(&self, before: i64) -> Result<usize> {
        Ok(self.conn.lock().unwrap().execute(
            "DELETE FROM slack_inbox WHERE ts_num < ?1",
            params![before as f64 / 1000.0],
        )?)
    }

    /// Note that the Slack socket is open now (epoch ms `at`).
    pub fn set_slack_listened(&self, at: i64) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO slack_listened (id, at_ms) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET at_ms = ?1",
            params![at],
        )?;
        Ok(())
    }

    /// When the Slack socket was last known open (epoch ms), if ever.
    pub fn slack_listened(&self) -> Result<Option<i64>> {
        Ok(self
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT at_ms FROM slack_listened WHERE id = 1", [], |r| {
                r.get(0)
            })
            .optional()?)
    }

    // ---- factory messages ----

    /// Record where the card under `m.key` was posted, or what it shows
    /// now. Its first `created_at` is kept; `updated_at` is now.
    pub fn upsert_factory_message(&self, m: &crate::factory::FactoryMessage) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO factory_messages
               (key, channel, ts, recipient, created_at, text, blocks, image, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?5)
             ON CONFLICT(key) DO UPDATE SET channel = ?2, ts = ?3, recipient = ?4,
               text = ?6, blocks = ?7, image = ?8, updated_at = ?5",
            params![
                m.key,
                m.channel,
                m.ts,
                m.recipient,
                now_ms(),
                m.text,
                m.blocks,
                m.image.as_ref().map(|p| p.to_string_lossy().into_owned()),
            ],
        )?;
        Ok(())
    }

    /// Forget the factory messages last posted or edited before `before`
    /// (epoch ms): a press on one is ignored, a post under its key starts
    /// a new message. A card held as long goes too. How many messages
    /// went.
    pub fn prune_factory_messages(&self, before: i64) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM factory_held WHERE created_at < ?1",
            params![before],
        )?;
        Ok(conn.execute(
            "DELETE FROM factory_messages WHERE max(created_at, updated_at) < ?1",
            params![before],
        )?)
    }

    /// Hold `card` while you are at the desk: kept instead of posted,
    /// replacing one held under its key.
    pub fn hold_factory_card(&self, card: &orion_core::FactoryCard) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO factory_held (key, card, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET card = ?2",
            params![card.key, serde_json::to_string(card)?, now_ms()],
        )?;
        Ok(())
    }

    /// Forget the message recorded under `key`: it is gone from Slack (a
    /// reinstalled app's old DM), so nothing can edit or press it.
    pub fn forget_factory_message(&self, key: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM factory_messages WHERE key = ?1", params![key])?;
        Ok(())
    }

    /// Whether a card is held under `key` and it is fresh news
    /// (`FactoryCard::fresh`).
    pub fn held_factory_card_is_fresh(&self, key: &str) -> Result<bool> {
        let card: Option<String> = self
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT card FROM factory_held WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(card
            .and_then(|c| serde_json::from_str::<orion_core::FactoryCard>(&c).ok())
            .is_some_and(|c| c.fresh))
    }

    /// Forget the card held under `key`: whether there was one.
    pub fn drop_held_factory_card(&self, key: &str) -> Result<bool> {
        Ok(self
            .conn
            .lock()
            .unwrap()
            .execute("DELETE FROM factory_held WHERE key = ?1", params![key])?
            > 0)
    }

    /// Every card held, oldest first, taken: each comes back once.
    pub fn take_held_factory_cards(&self) -> Result<Vec<orion_core::FactoryCard>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let cards: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT card FROM factory_held ORDER BY created_at, rowid")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        tx.execute("DELETE FROM factory_held", [])?;
        tx.commit()?;
        Ok(cards
            .iter()
            .filter_map(|card| serde_json::from_str(card).ok())
            .collect())
    }

    /// Whether any card is held.
    pub fn any_held_factory_cards(&self) -> Result<bool> {
        Ok(self.conn.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM factory_held)",
            [],
            |r| r.get(0),
        )?)
    }

    /// The card posted under `key`, if one was.
    pub fn factory_message(&self, key: &str) -> Result<Option<crate::factory::FactoryMessage>> {
        self.factory_messages_where("key = ?1", params![key])
            .map(|mut found| found.pop())
    }

    /// The card that is message `ts` in `channel`, if it is one.
    pub fn factory_message_at(
        &self,
        channel: &str,
        ts: &str,
    ) -> Result<Option<crate::factory::FactoryMessage>> {
        self.factory_messages_where("channel = ?1 AND ts = ?2", params![channel, ts])
            .map(|mut found| found.pop())
    }

    fn factory_messages_where(
        &self,
        filter: &str,
        args: impl rusqlite::Params,
    ) -> Result<Vec<crate::factory::FactoryMessage>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT key, channel, ts, recipient, text, blocks, image
               FROM factory_messages WHERE {filter}"
        ))?;
        let rows = stmt.query_map(args, |r| {
            Ok(crate::factory::FactoryMessage {
                key: r.get(0)?,
                channel: r.get(1)?,
                ts: r.get(2)?,
                recipient: r.get(3)?,
                text: r.get(4)?,
                blocks: r.get(5)?,
                image: r.get::<_, Option<String>>(6)?.map(PathBuf::from),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- point lookups ----

    pub fn get_project(&self, id: &ProjectId) -> Result<Option<Project>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {PROJECT_COLUMNS} FROM projects WHERE id = ?1"
        ))?;
        let mut rows = stmt.query(params![id.as_str()])?;
        Ok(rows.next()?.map(row_to_project).transpose()?)
    }

    pub fn get_worktree(&self, id: &WorktreeId) -> Result<Option<Worktree>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {WORKTREE_COLUMNS} FROM worktrees WHERE id = ?1"
        ))?;
        let mut rows = stmt.query(params![id.as_str()])?;
        Ok(rows.next()?.map(row_to_worktree).transpose()?)
    }

    pub fn get_agent(&self, id: &AgentId) -> Result<Option<Agent>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare(&format!("SELECT {AGENT_COLUMNS} FROM agents WHERE id = ?1"))?;
        let mut rows = stmt.query(params![id.as_str()])?;
        Ok(rows.next()?.map(row_to_agent).transpose()?)
    }

    pub fn get_terminal(&self, id: &TerminalId) -> Result<Option<TerminalTab>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TERMINAL_COLUMNS} FROM terminals WHERE id = ?1"
        ))?;
        let mut rows = stmt.query(params![id.as_str()])?;
        Ok(rows.next()?.map(row_to_terminal).transpose()?)
    }

    pub fn count_terminals(&self, worktree_id: &WorktreeId) -> Result<i64> {
        Ok(self.conn.lock().unwrap().query_row(
            "SELECT COUNT(*) FROM terminals WHERE worktree_id = ?1",
            params![worktree_id.as_str()],
            |r| r.get(0),
        )?)
    }

    /// The worktree's RUN TERMINALS, oldest first. The DAEMON keeps one per
    /// worktree; a list, so a stray second row can still be found and stopped.
    pub fn run_terminals_in(&self, worktree_id: &WorktreeId) -> Result<Vec<TerminalTab>> {
        self.command_terminals_in(worktree_id, false)
    }

    /// The worktree's SETUP TERMINALS, oldest first: the one its create
    /// ran, while it runs or after it failed.
    pub fn setup_terminals_in(&self, worktree_id: &WorktreeId) -> Result<Vec<TerminalTab>> {
        self.command_terminals_in(worktree_id, true)
    }

    /// The worktree's terminals that run a command: its setup's when
    /// `setup`, else its run's.
    fn command_terminals_in(
        &self,
        worktree_id: &WorktreeId,
        setup: bool,
    ) -> Result<Vec<TerminalTab>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TERMINAL_COLUMNS} FROM terminals WHERE worktree_id = ?1 AND run_command IS NOT NULL AND setup = ?2 ORDER BY created_at"
        ))?;
        let rows = stmt
            .query_map(params![worktree_id.as_str(), setup], row_to_terminal)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- whole tree ----

    /// Every worktree, with the ports its runs have served: what STACK
    /// STATUS walks each poll.
    pub fn worktrees_with_ports(&self) -> Result<Vec<(Worktree, Vec<u16>)>> {
        let conn = self.conn.lock().unwrap();
        let rows = conn
            .prepare(&format!(
                "SELECT {WORKTREE_COLUMNS}, known_ports FROM worktrees ORDER BY is_main DESC, sort_order, created_at"
            ))?
            .query_map([], |r| {
                let ports: Option<String> = r.get(WORKTREE_COLUMN_COUNT)?;
                Ok((row_to_worktree(r)?, parse_ports(ports.as_deref())))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn load_tree(&self) -> Result<TreeRows> {
        let conn = self.conn.lock().unwrap();

        let projects = conn
            .prepare(&format!(
                "SELECT {PROJECT_COLUMNS} FROM projects ORDER BY sort_order, created_at"
            ))?
            .query_map([], row_to_project)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let worktrees = conn
            .prepare(&format!(
                "SELECT {WORKTREE_COLUMNS} FROM worktrees ORDER BY is_main DESC, sort_order, created_at"
            ))?
            .query_map([], row_to_worktree)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let agents = conn
            .prepare(&format!(
                "SELECT {AGENT_COLUMNS} FROM agents ORDER BY sort_order, created_at"
            ))?
            .query_map([], row_to_agent)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let terminals = conn
            .prepare(&format!(
                "SELECT {TERMINAL_COLUMNS} FROM terminals ORDER BY sort_order, created_at"
            ))?
            .query_map([], row_to_terminal)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        Ok((projects, worktrees, agents, terminals))
    }

    // ---- ui state ----

    pub fn save_ui_state(&self, json: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO ui_state (id, json) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET json = excluded.json",
            params![json],
        )?;
        Ok(())
    }

    pub fn load_ui_state(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT json FROM ui_state WHERE id = 1")?;
        let mut rows = stmt.query([])?;
        Ok(rows.next()?.map(|r| r.get::<_, String>(0)).transpose()?)
    }
}

// ---- row shapes ----
//
// One column list and one row mapper per entity, shared by the point
// lookups and `load_tree`, so a row can never read differently depending
// on which path fetched it. The column order is the mapper's contract.

// Column orders the `row_to_*` mappers below read.
const PROJECT_COLUMNS: &str = "id, name, repo_path, sort_order";
const WORKTREE_COLUMNS: &str = "id, project_id, path, branch, is_main, sort_order";
/// How many columns [`WORKTREE_COLUMNS`] names: the index of a column read after them.
const WORKTREE_COLUMN_COUNT: usize = 6;
const AGENT_COLUMNS: &str = "id, worktree_id, name, status, archived, kind, \
                             claude_session_id, sort_order, status_changed_at, model, effort, \
                             archived_at, unseen, recent_prompts, custom_harness, \
                             usage_limit, automation";
const TERMINAL_COLUMNS: &str = "id, worktree_id, name, sort_order, run_command, setup";
const LINK_COLUMNS: &str = "id, worktree_id, url, sort_order";

fn row_to_project(r: &rusqlite::Row) -> rusqlite::Result<Project> {
    Ok(Project {
        id: ProjectId(r.get(0)?),
        name: r.get(1)?,
        repo_path: PathBuf::from(r.get::<_, String>(2)?),
        sort_order: r.get(3)?,
    })
}

fn row_to_worktree(r: &rusqlite::Row) -> rusqlite::Result<Worktree> {
    Ok(Worktree {
        id: WorktreeId(r.get(0)?),
        project_id: ProjectId(r.get(1)?),
        path: PathBuf::from(r.get::<_, String>(2)?),
        branch: r.get(3)?,
        is_main: r.get::<_, i64>(4)? != 0,
        sort_order: r.get(5)?,
    })
}

/// `alive` is daemon state, not a column: the registry fills it in from
/// its session table after the read.
fn row_to_agent(r: &rusqlite::Row) -> rusqlite::Result<Agent> {
    Ok(Agent {
        id: AgentId(r.get(0)?),
        worktree_id: WorktreeId(r.get(1)?),
        name: r.get(2)?,
        status: AgentStatus::parse(&r.get::<_, String>(3)?).unwrap_or(AgentStatus::Fresh),
        archived: r.get::<_, i64>(4)? != 0,
        kind: parse_agent_kind(&r.get::<_, String>(5)?),
        session_id: r.get(6)?,
        sort_order: r.get(7)?,
        status_changed_at: r.get(8)?,
        model: r.get(9)?,
        effort: r.get(10)?,
        archived_at: r.get(11)?,
        unseen: r.get::<_, i64>(12)? != 0,
        alive: false,
        recent_prompts: parse_prompts(r.get::<_, Option<String>>(13)?.as_deref()),
        custom_harness: r.get(14)?,
        usage_limit: parse_usage_limit(r.get::<_, Option<String>>(15)?.as_deref()),
        automation: r.get(16)?,
    })
}

/// A stored kind string back into its kind. Bare `"custom"` never parses
/// through [`AgentKind::parse`] (a custom harness is meaningless without
/// its registry id), so the row mappers name it here instead; anything
/// else unknown reads as the default rather than failing the row load.
fn parse_agent_kind(raw: &str) -> AgentKind {
    if raw.trim() == AgentKind::Custom.as_str() {
        AgentKind::Custom
    } else {
        AgentKind::parse(raw).unwrap_or_default()
    }
}

/// The `recent_prompts` column: NULL is the empty history, and a column
/// that will not parse (a hand edit, a downgrade) reads as empty too
/// rather than failing every row load.
///
/// Injected prompts are dropped on the way out as well as on the way in
/// (`prompt_history::is_injected`): a orion that recorded them before
/// the filter existed left them in the column, and reading is where a row
/// meets that history again. Every write goes through this same mapper
/// first, so the next prompt a session takes persists the pruned list.
fn parse_prompts(json: Option<&str>) -> Vec<PromptEntry> {
    let stored: Vec<PromptEntry> = json
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    stored
        .into_iter()
        .filter(|p| !crate::prompt_history::is_injected(&p.text))
        .collect()
}

/// The `usage_limit` column: NULL is no limit, and so is a column that
/// will not parse (a hand edit, a newer build's shape) — a row never
/// fails to load over it.
fn parse_usage_limit(json: Option<&str>) -> Option<UsageLimit> {
    serde_json::from_str(json?).ok()
}

/// `worktrees.known_ports` back to its ports.
fn parse_ports(text: Option<&str>) -> Vec<u16> {
    text.unwrap_or_default()
        .split(',')
        .filter_map(|p| p.trim().parse().ok())
        .collect()
}

/// `alive` is daemon state, filled in by the registry like the agent's.
fn row_to_terminal(r: &rusqlite::Row) -> rusqlite::Result<TerminalTab> {
    Ok(TerminalTab {
        id: TerminalId(r.get(0)?),
        worktree_id: WorktreeId(r.get(1)?),
        name: r.get(2)?,
        sort_order: r.get(3)?,
        alive: false,
        run_command: r.get(4)?,
        setup: r.get(5)?,
        run: Default::default(),
    })
}

fn row_to_link(r: &rusqlite::Row) -> rusqlite::Result<Link> {
    Ok(Link {
        id: LinkId(r.get(0)?),
        worktree_id: WorktreeId(r.get(1)?),
        url: r.get(2)?,
        sort_order: r.get(3)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A red session is unsent until a message is posted about its wait:
    /// one still open, or one posted since it turned red (answered or
    /// not), covers it. A new wait after an old answered message, or
    /// once archived, is judged afresh.
    #[test]
    fn a_waiting_session_is_unsent_until_a_message_covers_its_wait() {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: ProjectId::generate(),
            name: "demo".into(),
            repo_path: "/tmp/demo".into(),
            sort_order: 0,
        };
        store.insert_project(&project).unwrap();
        let worktree = Worktree {
            id: WorktreeId::generate(),
            project_id: project.id.clone(),
            path: "/tmp/demo".into(),
            branch: "main".into(),
            is_main: true,
            sort_order: 0,
        };
        store.insert_worktree(&worktree).unwrap();
        let agent = Agent {
            id: AgentId::generate(),
            worktree_id: worktree.id.clone(),
            name: "asks".into(),
            status: AgentStatus::Running,
            archived: false,
            archived_at: 0,
            unseen: false,
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            session_id: None,
            sort_order: 0,
            status_changed_at: 0,
            alive: false,
            recent_prompts: Vec::new(),
            usage_limit: None,
            automation: None,
        };
        store.insert_agent(&agent).unwrap();
        let unsent = |store: &Store| -> Vec<AgentId> {
            store
                .unsent_waiting_agents()
                .unwrap()
                .into_iter()
                .map(|a| a.id)
                .collect()
        };
        let tick = || std::thread::sleep(std::time::Duration::from_millis(3));

        assert!(unsent(&store).is_empty(), "running is not waiting");
        store
            .set_agent_status(&agent.id, AgentStatus::NeedsFeedback)
            .unwrap();
        assert_eq!(unsent(&store), std::slice::from_ref(&agent.id));

        tick();
        let message = crate::phone::PhoneMessage {
            channel: "D1".into(),
            ts: "1.0001".into(),
            agent: agent.id.clone(),
            kind: orion_core::away::PhoneKind::Question,
            blocks: "[]".into(),
            reason: None,
        };
        store.insert_phone_message(&message).unwrap();
        assert!(unsent(&store).is_empty(), "an open message covers it");
        store
            .set_phone_answered("D1", "1.0001", Some(crate::phone::ANSWERED_BY_PHONE))
            .unwrap();
        assert!(
            unsent(&store).is_empty(),
            "answered on the phone while still red: still covered"
        );
        store
            .set_phone_answered("D1", "1.0001", Some("orion"))
            .unwrap();
        assert_eq!(
            unsent(&store),
            std::slice::from_ref(&agent.id),
            "closed in orion while still red: a newer dialog"
        );
        for superseded in ["moved", "resent"] {
            store
                .set_phone_answered("D1", "1.0001", Some(superseded))
                .unwrap();
            assert_eq!(
                unsent(&store),
                std::slice::from_ref(&agent.id),
                "{superseded} with no copy below (its post failed): still unsent"
            );
            assert_eq!(
                store.phone_message_answered("D1", "1.0001").unwrap(),
                Some(superseded.to_string())
            );
        }
        store
            .set_phone_answered("D1", "1.0001", Some(crate::phone::ANSWERED_BY_PHONE))
            .unwrap();

        tick();
        store
            .set_agent_status(&agent.id, AgentStatus::Running)
            .unwrap();
        store
            .set_agent_status(&agent.id, AgentStatus::NeedsFeedback)
            .unwrap();
        assert_eq!(
            unsent(&store),
            std::slice::from_ref(&agent.id),
            "a new wait"
        );

        store.set_agent_archived(&agent.id, true).unwrap();
        assert!(unsent(&store).is_empty(), "archived");
    }

    #[test]
    fn roundtrip_tree() {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: ProjectId::generate(),
            name: "demo".into(),
            repo_path: "/tmp/demo".into(),
            sort_order: 0,
        };
        store.insert_project(&project).unwrap();
        let worktree = Worktree {
            id: WorktreeId::generate(),
            project_id: project.id.clone(),
            path: "/tmp/demo".into(),
            branch: "main".into(),
            is_main: true,
            sort_order: 0,
        };
        store.insert_worktree(&worktree).unwrap();
        let agent = Agent {
            id: AgentId::generate(),
            worktree_id: worktree.id.clone(),
            name: "agent-1".into(),
            status: AgentStatus::Running,
            archived: false,
            archived_at: 0,
            unseen: false,
            kind: AgentKind::Claude,
            custom_harness: None,
            model: Some("opus".into()),
            effort: Some("high".into()),
            session_id: Some("sess-123".into()),
            sort_order: 0,
            status_changed_at: 0,
            alive: false,
            recent_prompts: Vec::new(),
            usage_limit: None,
            automation: None,
        };
        let pr_url = "https://github.com/oliverkidd/orion/pull/42";
        store
            .insert_agent_with_launch_context(&agent, false, Some(pr_url))
            .unwrap();
        let codex_agent = Agent {
            id: AgentId::generate(),
            worktree_id: worktree.id.clone(),
            name: "agent-2".into(),
            status: AgentStatus::Fresh,
            archived: false,
            archived_at: 0,
            unseen: false,
            kind: AgentKind::Codex,
            custom_harness: None,
            model: None,
            effort: None,
            session_id: None,
            sort_order: 1,
            status_changed_at: 0,
            alive: false,
            recent_prompts: Vec::new(),
            usage_limit: None,
            automation: None,
        };
        store.insert_agent(&codex_agent).unwrap();
        let cursor_agent = Agent {
            id: AgentId::generate(),
            worktree_id: worktree.id.clone(),
            name: "agent-3".into(),
            status: AgentStatus::Fresh,
            archived: false,
            archived_at: 0,
            unseen: false,
            kind: AgentKind::Cursor,
            custom_harness: None,
            model: None,
            effort: None,
            session_id: None,
            sort_order: 2,
            status_changed_at: 0,
            alive: false,
            recent_prompts: Vec::new(),
            usage_limit: None,
            automation: None,
        };
        store.insert_agent(&cursor_agent).unwrap();
        let titled_agent = Agent {
            id: AgentId::generate(),
            worktree_id: worktree.id.clone(),
            name: "agent-4".into(),
            status: AgentStatus::Fresh,
            archived: false,
            archived_at: 0,
            unseen: false,
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            session_id: None,
            sort_order: 3,
            status_changed_at: 0,
            alive: false,
            recent_prompts: Vec::new(),
            usage_limit: None,
            // An automation's session keeps its tag (migration 35).
            automation: Some("bug_fixer".into()),
        };
        store
            .insert_agent_with_auto_title(&titled_agent, true)
            .unwrap();

        let (projects, worktrees, agents, _terms) = store.load_tree().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(worktrees.len(), 1);
        assert_eq!(agents.len(), 4);
        assert_eq!(agents[0].status, AgentStatus::Running);
        assert_eq!(agents[0].kind, AgentKind::Claude);
        assert_eq!(agents[0].session_id.as_deref(), Some("sess-123"));
        assert_eq!(agents[0].model.as_deref(), Some("opus"));
        assert_eq!(agents[0].effort.as_deref(), Some("high"));
        assert_eq!(agents[0].custom_harness, None, "built-ins store no id");
        assert_eq!(agents[0].automation, None, "one you started has no tag");
        assert!(agents
            .iter()
            .any(|a| a.id == titled_agent.id && a.automation.as_deref() == Some("bug_fixer")));
        assert_eq!(
            store.agent_pr_url(&agents[0].id).unwrap().as_deref(),
            Some(pr_url)
        );
        assert_eq!(store.agent_pr_url(&agents[1].id).unwrap(), None);

        // A Custom row round-trips its registry id beside the kind, so
        // respawns find the same entry (migration 27).
        let custom = Agent {
            id: AgentId::generate(),
            worktree_id: worktree.id.clone(),
            name: "agy-1".into(),
            status: AgentStatus::Fresh,
            archived: false,
            archived_at: 0,
            unseen: false,
            kind: AgentKind::Custom,
            custom_harness: Some("agy".into()),
            model: Some("big-1".into()),
            effort: None,
            session_id: None,
            sort_order: 0,
            status_changed_at: 0,
            alive: false,
            recent_prompts: Vec::new(),
            usage_limit: None,
            automation: None,
        };
        store.insert_agent(&custom).unwrap();
        let (_, _, reloaded, _) = store.load_tree().unwrap();
        let back = reloaded.iter().find(|a| a.id == custom.id).unwrap();
        assert_eq!(back.kind, AgentKind::Custom);
        assert_eq!(back.custom_harness.as_deref(), Some("agy"));
        assert_eq!(back.model.as_deref(), Some("big-1"));
        assert_eq!(agents[1].kind, AgentKind::Codex);
        assert_eq!(agents[1].model, None);
        assert_eq!(agents[2].kind, AgentKind::Cursor);
        assert_eq!(store.agent_pr_url(&agents[3].id).unwrap(), None);
    }

    /// A factory card is found by its key (a second post edits it) and by
    /// where it sits (a press on it); a second post under the key moves
    /// what it shows, never adds a row.
    #[test]
    fn factory_messages_are_kept_by_key_and_found_by_place() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.factory_message("pr:x:verdict").unwrap().is_none());
        let mut m = crate::factory::FactoryMessage {
            key: "issue:RIPLO-1:thin".into(),
            channel: "D2".into(),
            ts: "100.1".into(),
            recipient: "U2".into(),
            text: "RIPLO-1".into(),
            blocks: "[]".into(),
            image: None,
        };
        store.upsert_factory_message(&m).unwrap();
        assert_eq!(store.factory_message(&m.key).unwrap(), Some(m.clone()));
        m.blocks = r#"[{"type":"context"}]"#.into();
        m.image = Some(PathBuf::from("/tmp/grid.png"));
        store.upsert_factory_message(&m).unwrap();
        assert_eq!(
            store.factory_message_at("D2", "100.1").unwrap(),
            Some(m.clone())
        );
        assert!(store.factory_message_at("D1", "100.1").unwrap().is_none());
        // Touched just now: a week's prune keeps it, a later one doesn't.
        assert_eq!(
            store
                .prune_factory_messages(now_ms() - FACTORY_MESSAGES_KEEP_MS)
                .unwrap(),
            0
        );
        assert_eq!(store.prune_factory_messages(now_ms() + 1).unwrap(), 1);
        assert!(store.factory_message(&m.key).unwrap().is_none());
    }

    /// A card held while you are at the desk is kept by key, dropped when
    /// it is answered in orion, and taken to Slack once: a second take
    /// finds nothing.
    #[test]
    fn held_factory_cards_are_taken_once() {
        let store = Store::open_in_memory().unwrap();
        let card = |key: &str, text: &str| orion_core::FactoryCard {
            fresh: false,
            key: key.into(),
            to: orion_core::CardRecipient::Owner,
            text: text.into(),
            blocks: serde_json::json!([]),
            image: None,
        };
        assert!(!store.any_held_factory_cards().unwrap());
        store
            .hold_factory_card(&card("pr:a:verdict", "first"))
            .unwrap();
        store
            .hold_factory_card(&card("issue:R-1:stalled", "x"))
            .unwrap();
        store
            .hold_factory_card(&card("pr:a:verdict", "again"))
            .unwrap();
        store
            .hold_factory_card(&card("issue:R-2:dead", "y"))
            .unwrap();
        assert!(store.drop_held_factory_card("issue:R-2:dead").unwrap());
        assert!(!store.drop_held_factory_card("issue:R-2:dead").unwrap());
        assert!(store.any_held_factory_cards().unwrap());
        let taken = store.take_held_factory_cards().unwrap();
        let texts: Vec<(&str, &str)> = taken
            .iter()
            .map(|c| (c.key.as_str(), c.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            [("pr:a:verdict", "again"), ("issue:R-1:stalled", "x")]
        );
        assert!(store.take_held_factory_cards().unwrap().is_empty());
        assert!(!store.any_held_factory_cards().unwrap());
    }

    /// Read marks are keyed by PR URL and outlive the worktree they were
    /// noticed on, so they live in their own table with no foreign key: no
    /// row here is ever cascaded away by a checkout being deleted.
    #[test]
    fn pr_seen_marks_roundtrip_and_overwrite() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.load_pr_seen().unwrap().is_empty());

        let url = "https://github.com/o/r/pull/7";
        store.mark_pr_seen(url, "2024-04-25T19:55:42Z").unwrap();
        let seen = store.load_pr_seen().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].url, url);
        assert_eq!(seen[0].marker, "2024-04-25T19:55:42Z");

        // Opening it again moves the mark rather than adding a second row.
        store.mark_pr_seen(url, "2024-04-27T09:00:00Z").unwrap();
        let seen = store.load_pr_seen().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].marker, "2024-04-27T09:00:00Z");

        // An empty marker is a real answer: opened, nobody had posted yet.
        store.mark_pr_seen(url, "").unwrap();
        assert_eq!(store.load_pr_seen().unwrap()[0].marker, "");
    }

    /// A read mark goes once nobody has moved it in the keep: one read
    /// since stays, and reading a pull request again is what keeps its
    /// mark.
    #[test]
    fn pr_seen_marks_nobody_moved_are_pruned() {
        let store = Store::open_in_memory().unwrap();
        let (old, read) = (
            "https://github.com/o/r/pull/7",
            "https://github.com/o/r/pull/9",
        );
        store.mark_pr_seen(old, "a").unwrap();
        store.mark_pr_seen(read, "b").unwrap();
        let long_ago = now_ms() - PR_SEEN_KEEP_MS - 1;
        store
            .conn
            .lock()
            .unwrap()
            .execute("UPDATE pr_seen SET seen_at = ?1", params![long_ago])
            .unwrap();
        store.mark_pr_seen(read, "c").unwrap();

        assert_eq!(store.prune_pr_seen(now_ms() - PR_SEEN_KEEP_MS).unwrap(), 1);
        let seen = store.load_pr_seen().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!((seen[0].url.as_str(), seen[0].marker.as_str()), (read, "c"));
        assert_eq!(store.prune_pr_seen(now_ms() - PR_SEEN_KEEP_MS).unwrap(), 0);
    }

    #[test]
    fn link_crud_roundtrip_and_cascade() {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: ProjectId::generate(),
            name: "demo".into(),
            repo_path: "/tmp/demo".into(),
            sort_order: 0,
        };
        store.insert_project(&project).unwrap();
        let worktree = Worktree {
            id: WorktreeId::generate(),
            project_id: project.id.clone(),
            path: "/tmp/demo".into(),
            branch: "main".into(),
            is_main: true,
            sort_order: 0,
        };
        store.insert_worktree(&worktree).unwrap();

        assert_eq!(store.next_link_sort_order(&worktree.id).unwrap(), 0);
        let link = Link {
            id: LinkId::generate(),
            worktree_id: worktree.id.clone(),
            url: "https://github.com/o/r/pull/7".into(),
            sort_order: store.next_link_sort_order(&worktree.id).unwrap(),
        };
        store.insert_link(&link).unwrap();
        assert_eq!(store.next_link_sort_order(&worktree.id).unwrap(), 1);

        store
            .set_link_url(&link.id, "https://example.dev/spec")
            .unwrap();
        let read = store.get_link(&link.id).unwrap().unwrap();
        assert_eq!(read.url, "https://example.dev/spec");
        assert_eq!(read.worktree_id, worktree.id);
        assert_eq!(store.load_links().unwrap().len(), 1);

        store.delete_link(&link.id).unwrap();
        assert!(store.get_link(&link.id).unwrap().is_none());

        // Links hang off the worktree: deleting the project cascades
        // through it.
        store.insert_link(&link).unwrap();
        store.delete_project(&project.id).unwrap();
        assert!(store.load_links().unwrap().is_empty());
    }

    /// Real upgrade path: a v9 database still carrying `todos` rows walks
    /// the whole chain — 10's rebuild, 15's rename, 21's DROP — and lands
    /// with the table retired rather than erroring partway.
    #[test]
    fn migration_21_retires_notes_from_a_v9_database() {
        let path = std::env::temp_dir().join(format!("orion-mig21-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            for (i, migration) in MIGRATIONS.iter().take(9).enumerate() {
                conn.execute_batch(&format!(
                    "BEGIN; {migration}; PRAGMA user_version = {}; COMMIT;",
                    i + 1
                ))
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO projects (id, name, repo_path, sort_order, created_at) VALUES ('p1', 'p', '/tmp/p', 0, 0);
                 INSERT INTO worktrees (id, project_id, path, branch, is_main, sort_order, created_at) VALUES ('w1', 'p1', '/tmp/p', 'main', 1, 0, 0);
                 INSERT INTO todos (id, worktree_id, text, done, sort_order, created_at) VALUES ('t1', 'w1', 'old note', 1, 3, 0);",
            )
            .unwrap();
        }

        let store = Store::open(&path, &[]).unwrap();
        // The project survived the walk; neither the original table name nor
        // the renamed one is left behind.
        assert_eq!(store.load_tree().unwrap().0.len(), 1);
        let conn = store.conn.lock().unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('notes', 'todos')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
        drop(conn);
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    /// `orion open-link` reads the account a session runs on from the
    /// database the daemon has open, without writing to it.
    #[test]
    fn a_sessions_account_reads_from_the_database_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orion.db");
        let store = Store::open(&path, &[]).unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "INSERT INTO projects (id, name, repo_path, sort_order, created_at) VALUES ('p1', 'p', '/tmp/p', 0, 0);
                 INSERT INTO worktrees (id, project_id, path, branch, is_main, sort_order, created_at) VALUES ('w1', 'p1', '/tmp/p', 'main', 1, 0, 0);
                 INSERT INTO agents (id, worktree_id, name, created_at, kind, custom_harness) VALUES ('a1', 'w1', 'a', 0, 'claude', 'claude-work');
                 INSERT INTO agents (id, worktree_id, name, created_at, kind) VALUES ('a2', 'w1', 'b', 0, 'codex');",
            )
            .unwrap();
        assert_eq!(
            Store::agent_account(&path, "a1").unwrap().as_deref(),
            Some("claude-work")
        );
        assert_eq!(
            Store::agent_account(&path, "a2").unwrap().as_deref(),
            Some("codex")
        );
        assert_eq!(Store::agent_account(&path, "gone").unwrap(), None);
        assert!(Store::agent_account(&dir.path().join("none.db"), "a1").is_err());
        // `orion factory skip` finds a session by name, any case.
        let found = Store::skip_lookup(&path, "B").unwrap();
        assert_eq!(found.named, ["a2"]);
        assert_eq!(found.live, ["a1", "a2"]);
        assert_eq!(
            found.projects,
            [("p1".to_string(), PathBuf::from("/tmp/p"))]
        );
        assert!(
            found.worktrees.is_empty(),
            "the root is no worktree to remove"
        );
    }

    /// A database already at v21 gains nullable PR launch context without
    /// rewriting or invalidating its existing AGENT rows.
    #[test]
    fn migration_22_adds_pr_context_without_backfill() {
        let path = std::env::temp_dir().join(format!("orion-mig22-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            for (i, migration) in MIGRATIONS.iter().take(21).enumerate() {
                conn.execute_batch(&format!(
                    "BEGIN; {migration}; PRAGMA user_version = {}; COMMIT;",
                    i + 1
                ))
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO projects (id, name, repo_path, sort_order, created_at, workspace_id)
                   VALUES ('p1', 'p', '/tmp/p', 0, 0, 'default');
                 INSERT INTO worktrees (id, project_id, path, branch, is_main, sort_order, created_at, pinned)
                   VALUES ('w1', 'p1', '/tmp/p', 'main', 1, 0, 0, 0);
                 INSERT INTO agents (id, worktree_id, name, created_at)
                   VALUES ('a1', 'w1', 'existing', 0);",
            )
            .unwrap();
        }

        let store = Store::open(&path, &[]).unwrap();
        assert_eq!(store.agent_pr_url(&AgentId("a1".into())).unwrap(), None);
        // …and the later columns arrive NULL too (23: claude_title,
        // 24: recent_prompts — read as the empty history).
        assert_eq!(
            store.agent_claude_title(&AgentId("a1".into())).unwrap(),
            None
        );
        assert!(store
            .get_agent(&AgentId("a1".into()))
            .unwrap()
            .unwrap()
            .recent_prompts
            .is_empty());
        let version: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    /// Real upgrade path: a v12 database (pre-workspaces) walks the whole
    /// chain — 13 grouping its projects into 'default', 28 taking the
    /// groups away again — and its project loads untouched, with no
    /// workspace table left behind.
    #[test]
    fn migration_13_to_28_carries_a_pre_workspace_project_through() {
        let path = std::env::temp_dir().join(format!("orion-mig13-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            for (i, migration) in MIGRATIONS.iter().take(12).enumerate() {
                conn.execute_batch(&format!(
                    "BEGIN; {migration}; PRAGMA user_version = {}; COMMIT;",
                    i + 1
                ))
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO projects (id, name, repo_path, sort_order, created_at) VALUES ('p1', 'p', '/tmp/p', 0, 0);",
            )
            .unwrap();
        }

        let store = Store::open(&path, &[]).unwrap();
        let (projects, _, _, _) = store.load_tree().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].name, "p");
        assert_eq!(table_names(&store), table_names_without_workspaces());
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    /// Real upgrade path: a v17 database still carries the project divider
    /// columns (with data in them). Migration 18 drops them and the
    /// projects underneath load untouched.
    #[test]
    fn migration_18_drops_the_divider_columns() {
        let path = std::env::temp_dir().join(format!("orion-mig18-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            for (i, migration) in MIGRATIONS.iter().take(17).enumerate() {
                conn.execute_batch(&format!(
                    "BEGIN; {migration}; PRAGMA user_version = {}; COMMIT;",
                    i + 1
                ))
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO projects (id, name, repo_path, sort_order, created_at, divider_after, divider_label, divider_before, divider_before_label, workspace_id)
                   VALUES ('p1', 'one', '/tmp/one', 0, 0, 1, 'work', 1, 'top', 'default');
                 INSERT INTO projects (id, name, repo_path, sort_order, created_at, workspace_id)
                   VALUES ('p2', 'two', '/tmp/two', 1, 0, 'default');",
            )
            .unwrap();
        }

        let store = Store::open(&path, &[]).unwrap();
        let (projects, _, _, _) = store.load_tree().unwrap();
        assert_eq!(
            projects.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["one", "two"]
        );
        assert_eq!(projects[0].sort_order, 0);
        let columns: Vec<String> = store
            .conn
            .lock()
            .unwrap()
            .prepare("PRAGMA table_info(projects)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !columns.iter().any(|c| c.starts_with("divider")),
            "divider columns survived the migration: {columns:?}"
        );
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    /// Real upgrade path: a v13 database goes through both projects-table
    /// rebuilds (14 scoping repo uniqueness to a workspace, 28 making it
    /// global again). Each drops the old table — child rows must survive.
    #[test]
    fn migration_14_and_28_rebuilds_keep_the_children() {
        let path = std::env::temp_dir().join(format!("orion-mig14-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            for (i, migration) in MIGRATIONS.iter().take(13).enumerate() {
                conn.execute_batch(&format!(
                    "BEGIN; {migration}; PRAGMA user_version = {}; COMMIT;",
                    i + 1
                ))
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO projects (id, name, repo_path, sort_order, created_at, workspace_id) VALUES ('p1', 'p', '/tmp/p', 0, 0, 'default');
                 INSERT INTO worktrees (id, project_id, path, branch, is_main, sort_order, created_at) VALUES ('w1', 'p1', '/tmp/p', 'main', 1, 0, 0);
                 INSERT INTO agents (id, worktree_id, name, created_at) VALUES ('a1', 'w1', 'agent', 0);",
            )
            .unwrap();
        }

        let store = Store::open(&path, &[]).unwrap();
        let (projects, worktrees, agents, _) = store.load_tree().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(worktrees.len(), 1, "worktrees must survive the rebuild");
        assert_eq!(agents.len(), 1, "agents must survive the rebuild");

        // One repo is one project again: a second row for it is refused.
        let dup = Project {
            id: ProjectId("p2".into()),
            name: "p".into(),
            repo_path: PathBuf::from("/tmp/p"),
            sort_order: 1,
        };
        assert!(store.insert_project(&dup).is_err());

        // Path lookups need no scope.
        assert_eq!(
            store.project_by_path(Path::new("/tmp/p")).unwrap(),
            Some(ProjectId("p1".into()))
        );
        assert_eq!(store.project_by_path(Path::new("/tmp/q")).unwrap(), None);
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    /// Every table in the schema, sorted — what a migration test compares
    /// to prove nothing was left behind.
    fn table_names(store: &Store) -> Vec<String> {
        store
            .conn
            .lock()
            .unwrap()
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn a_checkin_thread_remembers_its_session_and_is_pruned() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.checkin_thread("1.1").unwrap(), None);
        store.insert_checkin_thread("1.1", None).unwrap();
        assert_eq!(store.checkin_thread("1.1").unwrap(), Some(None));
        let a = AgentId("a1".into());
        store.insert_checkin_thread("1.1", Some(&a)).unwrap();
        // Known again without a session: it keeps the one it had.
        store.insert_checkin_thread("1.1", None).unwrap();
        assert_eq!(store.checkin_thread("1.1").unwrap(), Some(Some(a)));
        assert_eq!(store.prune_checkin_threads(now_ms() + 1).unwrap(), 1);
        assert_eq!(store.checkin_thread("1.1").unwrap(), None);
    }

    fn table_names_without_workspaces() -> Vec<String> {
        [
            "agents",
            "checkin_threads",
            "factory_held",
            "factory_messages",
            "links",
            "phone_messages",
            "pr_seen",
            "projects",
            "slack_inbox",
            "slack_listened",
            "terminals",
            "ui_state",
            "worktrees",
        ]
        .map(String::from)
        .to_vec()
    }

    /// Real upgrade path, shaped like a real install: a v27 database with
    /// two workspaces, one repo registered in both (its root checkout a row
    /// under each), a checkout only the newer row knew, and the default
    /// workspace deleted. Migration 28 folds the two rows into the older
    /// one — every session, terminal and link under the newer row's root
    /// moves onto the survivor's root, the extra checkout moves across
    /// whole — renumbers the one list oldest workspace first, and leaves
    /// no workspace behind.
    #[test]
    fn migration_28_folds_a_repo_registered_in_two_workspaces_into_one_project() {
        let path = std::env::temp_dir().join(format!("orion-mig28-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            for (i, migration) in MIGRATIONS.iter().take(27).enumerate() {
                conn.execute_batch(&format!(
                    "BEGIN; {migration}; PRAGMA user_version = {}; COMMIT;",
                    i + 1
                ))
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO workspaces (id, name, active, created_at) VALUES ('ws-work', 'work', 1, 10);
                 INSERT INTO workspaces (id, name, active, created_at) VALUES ('ws-video', 'video', 0, 20);
                 INSERT INTO projects (id, name, repo_path, sort_order, created_at, workspace_id) VALUES
                   ('site-a', 'site', '/r/site', 1, 100, 'ws-work'),
                   ('api', 'api', '/r/api', 0, 50, 'ws-work'),
                   ('site-b', 'site', '/r/site', 0, 200, 'ws-video'),
                   ('film', 'film', '/r/film', 1, 60, 'ws-video');
                 DELETE FROM workspaces WHERE id = 'default';
                 INSERT INTO worktrees (id, project_id, path, branch, is_main, sort_order, created_at) VALUES
                   ('a-root', 'site-a', '/r/site', 'main', 1, 0, 100),
                   ('b-root', 'site-b', '/r/site', 'main', 1, 0, 200),
                   ('b-feat', 'site-b', '/r/site-wt/feat', 'feat', 0, 1, 210),
                   ('api-root', 'api', '/r/api', 'main', 1, 0, 50),
                   ('film-root', 'film', '/r/film', 'main', 1, 0, 60);
                 INSERT INTO agents (id, worktree_id, name, created_at) VALUES
                   ('ag-a', 'a-root', 'on a', 0),
                   ('ag-b', 'b-root', 'on b', 0),
                   ('ag-feat', 'b-feat', 'on feat', 0);
                 INSERT INTO terminals (id, worktree_id, name, created_at) VALUES ('t-b', 'b-root', 'shell', 0);
                 INSERT INTO links (id, worktree_id, url, created_at) VALUES ('l-b', 'b-root', 'https://x.test/1', 0);",
            )
            .unwrap();
        }

        let store = Store::open(&path, &[]).unwrap();
        let (projects, worktrees, agents, terminals) = store.load_tree().unwrap();
        // One `site`, the older row; the list reads workspace by workspace
        // (work's api then site, then video's film), renumbered from 0.
        assert_eq!(
            projects
                .iter()
                .map(|p| (p.id.as_str(), p.sort_order))
                .collect::<Vec<_>>(),
            [("api", 0), ("site-a", 1), ("film", 2)]
        );
        // The newer row's root is gone; its extra checkout moved across and
        // is not a second root.
        let site: Vec<_> = worktrees
            .iter()
            .filter(|w| w.project_id.as_str() == "site-a")
            .map(|w| (w.id.as_str(), w.is_main))
            .collect();
        assert_eq!(site, [("a-root", true), ("b-feat", false)]);
        assert!(!worktrees.iter().any(|w| w.id.as_str() == "b-root"));
        // Nothing that lived under it was lost.
        let home = |id: &str| {
            agents
                .iter()
                .find(|a| a.id.as_str() == id)
                .map(|a| a.worktree_id.as_str().to_string())
        };
        assert_eq!(home("ag-a").as_deref(), Some("a-root"));
        assert_eq!(home("ag-b").as_deref(), Some("a-root"));
        assert_eq!(home("ag-feat").as_deref(), Some("b-feat"));
        assert_eq!(terminals.len(), 1);
        assert_eq!(terminals[0].worktree_id.as_str(), "a-root");
        let links = store.load_links().unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].worktree_id.as_str(), "a-root");
        // No workspace table, no scratch tables, and one repo = one row.
        assert_eq!(table_names(&store), table_names_without_workspaces());
        assert_eq!(
            store.project_by_path(Path::new("/r/site")).unwrap(),
            Some(ProjectId("site-a".into()))
        );
        let version: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    /// Cloud sessions are gone: a stored cloud row comes back archived, so
    /// nothing boots a bare local `claude` in its name, while a local row
    /// beside it is untouched.
    #[test]
    fn migration_30_archives_cloud_rows() {
        let path = std::env::temp_dir().join(format!("orion-mig30-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            for (i, migration) in MIGRATIONS.iter().take(29).enumerate() {
                conn.execute_batch(&format!(
                    "BEGIN; {migration}; PRAGMA user_version = {}; COMMIT;",
                    i + 1
                ))
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO projects (id, name, repo_path, sort_order, created_at)
                   VALUES ('p1', 'p', '/tmp/p', 0, 0);
                 INSERT INTO worktrees (id, project_id, path, branch, is_main, sort_order, created_at)
                   VALUES ('w1', 'p1', '/tmp/p', 'main', 1, 0, 0);
                 INSERT INTO agents (id, worktree_id, name, created_at, unseen, cloud_session_id)
                   VALUES ('cloud', 'w1', 'in the cloud', 0, 1, 'session_016SiQW5Lem2LbnUf1A3undt'),
                          ('local', 'w1', 'on this machine', 0, 1, NULL);",
            )
            .unwrap();
        }

        let store = Store::open(&path, &[]).unwrap();
        let cloud = store.get_agent(&AgentId("cloud".into())).unwrap().unwrap();
        assert!(cloud.archived && cloud.archived_at > 0 && !cloud.unseen);
        let local = store.get_agent(&AgentId("local".into())).unwrap().unwrap();
        assert!(!local.archived && local.unseen);
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    /// A Claude account is Claude with its id beside: a store shaped like
    /// one an account ran on — built at the release before (29), with
    /// rows on the default account, on the account, archived and live, on
    /// a `harnesses` map CLI and on an account since removed — comes back
    /// with every row on a set-up account on `claude` under the same id,
    /// archive state and session id kept, and nothing else changed. Opened
    /// again, it stays as it is.
    #[test]
    fn migration_32_puts_account_rows_on_claude_with_their_id() {
        let path = std::env::temp_dir().join(format!("orion-mig32-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            for (i, migration) in MIGRATIONS.iter().take(29).enumerate() {
                conn.execute_batch(&format!(
                    "BEGIN; {migration}; PRAGMA user_version = {}; COMMIT;",
                    i + 1
                ))
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO projects (id, name, repo_path, sort_order, created_at)
                   VALUES ('p1', 'p', '/tmp/p', 0, 0);
                 INSERT INTO worktrees (id, project_id, path, branch, is_main, sort_order, created_at)
                   VALUES ('w1', 'p1', '/tmp/p', 'main', 1, 0, 0);
                 INSERT INTO agents (id, worktree_id, name, created_at, kind, custom_harness,
                                     archived, archived_at, claude_session_id, model, effort)
                   VALUES ('personal', 'w1', 'on the default', 0, 'claude', NULL, 0, 0, 's-1', 'opus', 'xhigh'),
                          ('old', 'w1', 'archived default', 0, 'claude', NULL, 1, 7, 's-2', NULL, NULL),
                          ('riplo', 'w1', 'on riplo', 0, 'custom', 'claude-engineering-riplo-ai', 0, 0, 's-3', 'opus', 'medium'),
                          ('riplo-old', 'w1', 'archived riplo', 0, 'custom', 'claude-engineering-riplo-ai', 1, 9, 's-4', NULL, NULL),
                          ('agy', 'w1', 'on agy', 0, 'custom', 'agy', 0, 0, NULL, NULL, NULL),
                          ('gone', 'w1', 'on a removed account', 0, 'custom', 'claude-gone', 0, 0, 's-5', NULL, NULL),
                          ('codex', 'w1', 'on codex', 0, 'codex', NULL, 0, 0, 's-6', NULL, NULL);",
            )
            .unwrap();
        }

        let accounts = ["claude-engineering-riplo-ai".to_string()];
        let check = |store: &Store| {
            let agent = |id: &str| store.get_agent(&AgentId(id.into())).unwrap().unwrap();
            let on = |id: &str| {
                let a = agent(id);
                (a.kind, a.custom_harness, a.archived, a.session_id)
            };
            let riplo = Some("claude-engineering-riplo-ai".to_string());
            assert_eq!(
                on("riplo"),
                (AgentKind::Claude, riplo.clone(), false, Some("s-3".into()))
            );
            assert_eq!(
                (agent("riplo").model, agent("riplo").effort),
                (Some("opus".into()), Some("medium".into()))
            );
            assert_eq!(
                on("riplo-old"),
                (AgentKind::Claude, riplo, true, Some("s-4".into()))
            );
            assert_eq!(agent("riplo-old").archived_at, 9);
            assert_eq!(
                on("personal"),
                (AgentKind::Claude, None, false, Some("s-1".into()))
            );
            assert_eq!(
                on("old"),
                (AgentKind::Claude, None, true, Some("s-2".into()))
            );
            assert_eq!(
                on("agy"),
                (AgentKind::Custom, Some("agy".into()), false, None)
            );
            assert_eq!(
                on("gone"),
                (
                    AgentKind::Custom,
                    Some("claude-gone".into()),
                    false,
                    Some("s-5".into())
                ),
                "no account holds it now: it stays what it was"
            );
            assert_eq!(
                on("codex"),
                (AgentKind::Codex, None, false, Some("s-6".into()))
            );
        };
        let store = Store::open(&path, &accounts).unwrap();
        check(&store);
        drop(store);
        let store = Store::open(&path, &[]).unwrap();
        check(&store);
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    /// Pi and Muse are gone: their stored rows come back archived, as
    /// custom rows naming the old harness — never re-read as Claude — and
    /// a row archived before keeps its stamp.
    #[test]
    fn migration_31_archives_pi_and_muse_rows_as_customs() {
        let path = std::env::temp_dir().join(format!("orion-mig31-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            for (i, migration) in MIGRATIONS.iter().take(30).enumerate() {
                conn.execute_batch(&format!(
                    "BEGIN; {migration}; PRAGMA user_version = {}; COMMIT;",
                    i + 1
                ))
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO projects (id, name, repo_path, sort_order, created_at)
                   VALUES ('p1', 'p', '/tmp/p', 0, 0);
                 INSERT INTO worktrees (id, project_id, path, branch, is_main, sort_order, created_at)
                   VALUES ('w1', 'p1', '/tmp/p', 'main', 1, 0, 0);
                 INSERT INTO agents (id, worktree_id, name, created_at, kind, archived, archived_at)
                   VALUES ('pi', 'w1', 'on pi', 0, 'pi', 0, 0),
                          ('muse', 'w1', 'on muse', 0, 'muse', 1, 42),
                          ('codex', 'w1', 'on codex', 0, 'codex', 0, 0);",
            )
            .unwrap();
        }

        let store = Store::open(&path, &[]).unwrap();
        let agent = |id: &str| store.get_agent(&AgentId(id.into())).unwrap().unwrap();
        let pi = agent("pi");
        assert_eq!(pi.kind, AgentKind::Custom);
        assert_eq!(pi.custom_harness.as_deref(), Some("pi"));
        assert!(pi.archived && pi.archived_at > 42);
        let muse = agent("muse");
        assert_eq!(
            (muse.kind, muse.custom_harness.as_deref()),
            (AgentKind::Custom, Some("muse"))
        );
        assert_eq!(muse.archived_at, 42, "archived before: the stamp stands");
        let codex = agent("codex");
        assert_eq!((codex.kind, codex.archived), (AgentKind::Codex, false));
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    #[test]
    fn auto_title_pending_lifecycle() {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: ProjectId::generate(),
            name: "p".into(),
            repo_path: "/tmp/p".into(),
            sort_order: 0,
        };
        store.insert_project(&project).unwrap();
        let wt = Worktree {
            id: WorktreeId::generate(),
            project_id: project.id.clone(),
            path: "/tmp/p".into(),
            branch: "main".into(),
            is_main: true,
            sort_order: 0,
        };
        store.insert_worktree(&wt).unwrap();
        let agent = |id: &str| Agent {
            id: AgentId(id.into()),
            worktree_id: wt.id.clone(),
            name: "agent-1".into(),
            status: AgentStatus::Fresh,
            archived: false,
            archived_at: 0,
            unseen: false,
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            session_id: None,
            sort_order: 0,
            status_changed_at: 0,
            alive: false,
            recent_prompts: Vec::new(),
            usage_limit: None,
            automation: None,
        };

        // Default-named session: pending until the agent titles it, and the
        // conditional rename fires exactly once.
        store
            .insert_agent_with_auto_title(&agent("a1"), true)
            .unwrap();
        let id = AgentId("a1".into());
        assert!(store.agent_auto_title_pending(&id).unwrap());
        assert!(store
            .rename_agent_if_auto_pending(&id, "Fix Login Redirect")
            .unwrap());
        assert!(!store.agent_auto_title_pending(&id).unwrap());
        assert!(!store
            .rename_agent_if_auto_pending(&id, "Second Attempt")
            .unwrap());
        assert_eq!(
            store.get_agent(&id).unwrap().unwrap().name,
            "Fix Login Redirect"
        );

        // A user rename retires the pending flag so a late agent attempt
        // can't clobber the user's choice.
        store
            .insert_agent_with_auto_title(&agent("a2"), true)
            .unwrap();
        let id = AgentId("a2".into());
        store.rename_agent(&id, "my session").unwrap();
        assert!(!store.agent_auto_title_pending(&id).unwrap());
        assert!(!store.rename_agent_if_auto_pending(&id, "Nope").unwrap());
        assert_eq!(store.get_agent(&id).unwrap().unwrap().name, "my session");

        // Custom-named sessions (plain insert) never pend; unknown ids
        // report not-pending instead of erroring.
        store.insert_agent(&agent("a3")).unwrap();
        assert!(!store
            .agent_auto_title_pending(&AgentId("a3".into()))
            .unwrap());
        assert!(!store
            .agent_auto_title_pending(&AgentId("ghost".into()))
            .unwrap());
    }

    /// CLAUDE TITLE SYNC bookkeeping: Claude's title is adopted only when
    /// it changed on Claude's side, a orion rename made since survives a
    /// re-read of Claude's older title, and the reply pushes the row's
    /// name only until Claude holds it.
    #[test]
    fn claude_title_follows_claude_without_undoing_a_orion_rename() {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: ProjectId::generate(),
            name: "p".into(),
            repo_path: "/tmp/p".into(),
            sort_order: 0,
        };
        store.insert_project(&project).unwrap();
        let wt = Worktree {
            id: WorktreeId::generate(),
            project_id: project.id.clone(),
            path: "/tmp/p".into(),
            branch: "main".into(),
            is_main: true,
            sort_order: 0,
        };
        store.insert_worktree(&wt).unwrap();
        let id = AgentId("a1".into());
        store
            .insert_agent_with_auto_title(
                &Agent {
                    id: id.clone(),
                    worktree_id: wt.id.clone(),
                    name: "agent-1".into(),
                    status: AgentStatus::Fresh,
                    archived: false,
                    archived_at: 0,
                    unseen: false,
                    kind: AgentKind::Claude,
                    custom_harness: None,
                    model: None,
                    effort: None,
                    session_id: None,
                    sort_order: 0,
                    status_changed_at: 0,
                    alive: false,
                    recent_prompts: Vec::new(),
                    usage_limit: None,
                    automation: None,
                },
                true,
            )
            .unwrap();
        let state = |store: &Store| store.agent_title_state(&id).unwrap().unwrap();

        // Fresh: nothing seen from Claude, nothing to push while pending.
        assert_eq!(store.agent_claude_title(&id).unwrap(), None);
        assert!(state(&store).auto_title_pending);
        assert_eq!(state(&store).to_push(), None);

        // `/rename` in Claude: adopted as a user rename, once.
        assert!(store.adopt_claude_title(&id, "From Claude").unwrap());
        assert!(!store.adopt_claude_title(&id, "From Claude").unwrap());
        let agent = store.get_agent(&id).unwrap().unwrap();
        assert_eq!(agent.name, "From Claude");
        assert!(!store.agent_auto_title_pending(&id).unwrap());
        assert_eq!(
            store.agent_claude_title(&id).unwrap().as_deref(),
            Some("From Claude")
        );
        assert_eq!(state(&store).to_push(), None, "the two agree");

        // `r` in orion: the row changes, Claude's title is unchanged, so
        // re-reading it must not revert the row — and the name is due a push.
        store.rename_agent(&id, "From Orion").unwrap();
        assert!(!store.adopt_claude_title(&id, "From Claude").unwrap());
        assert_eq!(store.get_agent(&id).unwrap().unwrap().name, "From Orion");
        assert_eq!(state(&store).to_push(), Some("From Orion"));

        // Claude took the push (or the user typed the same name there).
        assert!(store.adopt_claude_title(&id, "From Orion").unwrap());
        assert_eq!(state(&store).to_push(), None);

        // Unknown ids read as nothing rather than erroring.
        assert_eq!(
            store.agent_claude_title(&AgentId("ghost".into())).unwrap(),
            None
        );
        assert!(store
            .agent_title_state(&AgentId("ghost".into()))
            .unwrap()
            .is_none());
        assert!(!store
            .adopt_claude_title(&AgentId("ghost".into()), "x")
            .unwrap());
    }

    #[test]
    fn cascade_delete_project_removes_children() {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: ProjectId::generate(),
            name: "demo".into(),
            repo_path: "/tmp/demo".into(),
            sort_order: 0,
        };
        store.insert_project(&project).unwrap();
        let worktree = Worktree {
            id: WorktreeId::generate(),
            project_id: project.id.clone(),
            path: "/tmp/demo".into(),
            branch: "main".into(),
            is_main: true,
            sort_order: 0,
        };
        store.insert_worktree(&worktree).unwrap();
        store
            .insert_terminal(&TerminalTab {
                id: TerminalId::generate(),
                worktree_id: worktree.id.clone(),
                name: "shell".into(),
                sort_order: 0,
                alive: false,
                run_command: None,
                setup: false,
                run: Default::default(),
            })
            .unwrap();

        store.delete_project(&project.id).unwrap();
        let (projects, worktrees, _agents, terminals) = store.load_tree().unwrap();
        assert!(projects.is_empty());
        assert!(worktrees.is_empty());
        assert!(terminals.is_empty());
    }

    /// A SETUP TERMINAL's command rides `run_command` as a run's does; the
    /// `setup` column keeps it out of the worktree's runs, and it reads
    /// back as setup.
    #[test]
    fn setup_and_run_terminals_are_told_apart() {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: ProjectId::generate(),
            name: "demo".into(),
            repo_path: "/tmp/demo".into(),
            sort_order: 0,
        };
        store.insert_project(&project).unwrap();
        let worktree = Worktree {
            id: WorktreeId::generate(),
            project_id: project.id.clone(),
            path: "/tmp/demo".into(),
            branch: "main".into(),
            is_main: true,
            sort_order: 0,
        };
        store.insert_worktree(&worktree).unwrap();
        let command = |name: &str, setup| TerminalTab {
            id: TerminalId(name.into()),
            worktree_id: worktree.id.clone(),
            name: name.into(),
            sort_order: 0,
            alive: false,
            run_command: Some(format!("just {name}")),
            setup,
            run: Default::default(),
        };
        store.insert_terminal(&command("setup", true)).unwrap();
        store.insert_terminal(&command("run", false)).unwrap();

        let names = |rows: Vec<TerminalTab>| rows.into_iter().map(|t| t.name).collect::<Vec<_>>();
        assert_eq!(
            names(store.run_terminals_in(&worktree.id).unwrap()),
            ["run"]
        );
        assert_eq!(
            names(store.setup_terminals_in(&worktree.id).unwrap()),
            ["setup"]
        );
        let setup = store
            .get_terminal(&TerminalId("setup".into()))
            .unwrap()
            .unwrap();
        assert!(setup.setup && !setup.is_run());
    }

    #[test]
    fn sweep_disconnected_only_hits_live_statuses() {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: ProjectId::generate(),
            name: "p".into(),
            repo_path: "/tmp/p".into(),
            sort_order: 0,
        };
        store.insert_project(&project).unwrap();
        let wt = Worktree {
            id: WorktreeId::generate(),
            project_id: project.id.clone(),
            path: "/tmp/p".into(),
            branch: "main".into(),
            is_main: true,
            sort_order: 0,
        };
        store.insert_worktree(&wt).unwrap();
        for (name, status) in [
            ("a", AgentStatus::Running),
            ("b", AgentStatus::Finished),
            ("c", AgentStatus::NeedsFeedback),
        ] {
            store
                .insert_agent(&Agent {
                    id: AgentId(format!("agent-{name}")),
                    worktree_id: wt.id.clone(),
                    name: name.into(),
                    status,
                    archived: false,
                    archived_at: 0,
                    unseen: false,
                    kind: AgentKind::Claude,
                    custom_harness: None,
                    model: None,
                    effort: None,
                    session_id: None,
                    sort_order: 0,
                    status_changed_at: 0,
                    alive: false,
                    recent_prompts: Vec::new(),
                    usage_limit: None,
                    automation: None,
                })
                .unwrap();
        }
        // The red row is red over a usage limit: the limit goes with it.
        let limited = AgentId("agent-c".into());
        let limit = UsageLimit {
            reason: orion_core::LimitReason::RateLimit,
            message: Some("You've hit your session limit · resets 3:45pm".into()),
        };
        assert!(store.set_agent_usage_limit(&limited, Some(&limit)).unwrap());
        assert!(
            !store.set_agent_usage_limit(&limited, Some(&limit)).unwrap(),
            "the same limit again changes nothing"
        );
        let agent = store.get_agent(&limited).unwrap().unwrap();
        assert_eq!(agent.usage_limit.as_ref(), Some(&limit));
        assert_eq!(agent.limit_reached(), Some(&limit));
        let swept = store.sweep_disconnected().unwrap();
        assert_eq!(swept.len(), 2);
        let (_, _, agents, _) = store.load_tree().unwrap();
        assert_eq!(
            agents
                .iter()
                .filter(|a| a.status == AgentStatus::Disconnected)
                .count(),
            2
        );
        assert_eq!(
            agents
                .iter()
                .filter(|a| a.status == AgentStatus::Finished)
                .count(),
            1
        );
        assert!(agents.iter().all(|a| a.usage_limit.is_none()));
        assert!(
            !store.set_agent_usage_limit(&limited, None).unwrap(),
            "clearing a row with nothing recorded writes nothing"
        );
    }

    /// **Continue on** puts the row on another harness: kind, registry id,
    /// model and effort change together, and nothing else does.
    #[test]
    fn set_agent_harness_switches_the_row_and_keeps_the_rest() {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_project(&Project {
                id: ProjectId("p".into()),
                name: "p".into(),
                repo_path: "/tmp/p".into(),
                sort_order: 0,
            })
            .unwrap();
        store
            .insert_worktree(&Worktree {
                id: WorktreeId("w".into()),
                project_id: ProjectId("p".into()),
                path: "/tmp/p".into(),
                branch: "main".into(),
                is_main: true,
                sort_order: 0,
            })
            .unwrap();
        let id = AgentId("a".into());
        store
            .insert_agent(&Agent {
                id: id.clone(),
                worktree_id: WorktreeId("w".into()),
                name: "Fix Login".into(),
                status: AgentStatus::NeedsFeedback,
                archived: false,
                archived_at: 0,
                unseen: false,
                kind: AgentKind::Claude,
                custom_harness: None,
                model: Some("opus".into()),
                effort: Some("high".into()),
                session_id: Some("sid".into()),
                sort_order: 0,
                status_changed_at: 0,
                alive: false,
                recent_prompts: Vec::new(),
                usage_limit: None,
                automation: None,
            })
            .unwrap();
        store
            .set_agent_harness(&id, AgentKind::Claude, Some("claude-b"), Some("opus"), None)
            .unwrap();
        let moved = store.get_agent(&id).unwrap().unwrap();
        assert_eq!(moved.kind, AgentKind::Claude);
        assert_eq!(moved.custom_harness.as_deref(), Some("claude-b"));
        assert_eq!(moved.model.as_deref(), Some("opus"));
        assert_eq!(moved.effort, None);
        assert_eq!(moved.name, "Fix Login");
        assert_eq!(moved.session_id.as_deref(), Some("sid"));
        // And back: the default account carries no id.
        store
            .set_agent_harness(&id, AgentKind::Claude, None, None, None)
            .unwrap();
        let back = store.get_agent(&id).unwrap().unwrap();
        assert_eq!((back.kind, back.custom_harness), (AgentKind::Claude, None));
    }

    /// A `usage_limit` column a hand edit (or a newer build) left in a
    /// shape this build can't read is no limit, never a row that fails to
    /// load.
    #[test]
    fn an_unreadable_usage_limit_reads_as_none() {
        assert_eq!(parse_usage_limit(None), None);
        assert_eq!(parse_usage_limit(Some("not json")), None);
        assert_eq!(
            parse_usage_limit(Some(r#"{"reason":"a_reason_from_a_newer_build"}"#)),
            None
        );
        assert_eq!(
            parse_usage_limit(Some(r#"{"reason":"rate_limit","extra":1}"#)),
            Some(UsageLimit {
                reason: orion_core::LimitReason::RateLimit,
                message: None,
            })
        );
    }

    /// `Agent::unseen` rides along with the status: a live turn landing on
    /// finished raises it, staying there keeps it, leaving drops it. Fresh
    /// and archived rows never raise it, archiving takes it away, and a
    /// daemon restart leaves finished rows — flag included — alone.
    /// `mark_agent_seen` reports whether it had anything to clear.
    #[test]
    fn unseen_follows_the_status_and_clears_on_seen() {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: ProjectId::generate(),
            name: "demo".into(),
            repo_path: "/tmp/demo".into(),
            sort_order: 0,
        };
        store.insert_project(&project).unwrap();
        let worktree = Worktree {
            id: WorktreeId::generate(),
            project_id: project.id.clone(),
            path: "/tmp/demo".into(),
            branch: "main".into(),
            is_main: true,
            sort_order: 0,
        };
        store.insert_worktree(&worktree).unwrap();
        let seed = |name: &str, status: AgentStatus| {
            let agent = Agent {
                id: AgentId::generate(),
                worktree_id: worktree.id.clone(),
                name: name.into(),
                status,
                archived: false,
                archived_at: 0,
                unseen: false,
                kind: AgentKind::Claude,
                custom_harness: None,
                model: None,
                effort: None,
                session_id: None,
                sort_order: 0,
                status_changed_at: 0,
                alive: false,
                recent_prompts: Vec::new(),
                usage_limit: None,
                automation: None,
            };
            store.insert_agent(&agent).unwrap();
            agent.id
        };
        let unseen = |id: &AgentId| store.get_agent(id).unwrap().unwrap().unseen;
        let flip =
            |id: &AgentId, status: AgentStatus| store.set_agent_status(id, status).unwrap().1;

        let a = seed("a", AgentStatus::Running);
        assert!(!unseen(&a));
        assert!(flip(&a, AgentStatus::Finished), "yellow → green raises it");
        assert!(unseen(&a));
        assert!(flip(&a, AgentStatus::Finished), "staying finished keeps it");
        assert!(!flip(&a, AgentStatus::Running), "a new turn drops it");
        assert!(!unseen(&a));
        assert!(!flip(&a, AgentStatus::NeedsFeedback));
        assert!(
            flip(&a, AgentStatus::Finished),
            "red → green is a finish too"
        );
        assert!(
            store.mark_agent_seen(&a).unwrap(),
            "there was something to clear"
        );
        assert!(!unseen(&a));
        assert!(
            !store.mark_agent_seen(&a).unwrap(),
            "already clear: nothing to broadcast"
        );

        // The tree load carries it, same as the single-row read.
        flip(&a, AgentStatus::Running);
        flip(&a, AgentStatus::Finished);
        let (_, _, agents, _) = store.load_tree().unwrap();
        assert!(agents.iter().find(|x| x.id == a).unwrap().unseen);

        // Archiving takes it away, and an archived row never raises it.
        store.set_agent_archived(&a, true).unwrap();
        assert!(!unseen(&a));
        flip(&a, AgentStatus::Running);
        assert!(
            !flip(&a, AgentStatus::Finished),
            "archived rows are out of sight"
        );

        // A Stop orion never saw the prompt for is not a yellow → green.
        let b = seed("b", AgentStatus::Fresh);
        assert!(!flip(&b, AgentStatus::Finished));

        // A daemon restart disconnects live rows and leaves finished ones alone.
        let c = seed("c", AgentStatus::Running);
        assert!(flip(&c, AgentStatus::Finished));
        store.sweep_disconnected().unwrap();
        assert!(unseen(&c), "still waiting to be read after the restart");
    }

    /// RECENT PROMPTS: appended in order, pruned to the newest
    /// `RECENT_PROMPTS_KEPT`, read back by both row paths, and nothing
    /// for an id with no row.
    #[test]
    fn push_prompt_keeps_the_newest_bounded_history() {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: ProjectId("p1".into()),
            name: "p".into(),
            repo_path: "/tmp/p".into(),
            sort_order: 0,
        };
        store.insert_project(&project).unwrap();
        store
            .insert_worktree(&Worktree {
                id: WorktreeId("w1".into()),
                project_id: project.id.clone(),
                path: "/tmp/p".into(),
                branch: "main".into(),
                is_main: true,
                sort_order: 0,
            })
            .unwrap();
        let id = AgentId("a1".into());
        store
            .insert_agent(&Agent {
                id: id.clone(),
                worktree_id: WorktreeId("w1".into()),
                name: "agent-1".into(),
                status: AgentStatus::Fresh,
                archived: false,
                archived_at: 0,
                unseen: false,
                kind: AgentKind::Claude,
                custom_harness: None,
                model: None,
                effort: None,
                session_id: None,
                sort_order: 0,
                status_changed_at: 0,
                alive: false,
                recent_prompts: Vec::new(),
                usage_limit: None,
                automation: None,
            })
            .unwrap();
        let entry = |n: usize| PromptEntry {
            text: format!("prompt {n}"),
            submitted_at: 1_000 + n as i64,
        };
        assert!(store
            .get_agent(&id)
            .unwrap()
            .unwrap()
            .recent_prompts
            .is_empty());

        assert!(store.push_prompt(&id, &entry(1)).unwrap());
        assert!(store.push_prompt(&id, &entry(2)).unwrap());
        let got = store.get_agent(&id).unwrap().unwrap().recent_prompts;
        assert_eq!(got, vec![entry(1), entry(2)], "oldest first");

        // Past the cap the oldest fall off the front.
        for n in 3..=(RECENT_PROMPTS_KEPT + 2) {
            assert!(store.push_prompt(&id, &entry(n)).unwrap());
        }
        let got = store.get_agent(&id).unwrap().unwrap().recent_prompts;
        assert_eq!(got.len(), RECENT_PROMPTS_KEPT);
        assert_eq!(got.first(), Some(&entry(3)));
        assert_eq!(got.last(), Some(&entry(RECENT_PROMPTS_KEPT + 2)));

        // `load_tree` reads the same column through the same mapper.
        let (_, _, agents, _) = store.load_tree().unwrap();
        assert_eq!(agents[0].recent_prompts, got);

        // A history an older orion wrote with injected prompts in it
        // reads back without them, and the next push persists the
        // pruning rather than carrying them along.
        let injected = PromptEntry {
            text: r#"<cross-session-message from="uds:/tmp/cc-socks/1.sock"> hi"#.into(),
            submitted_at: 2_000,
        };
        let typed = PromptEntry {
            text: "what broke the cards".into(),
            submitted_at: 2_001,
        };
        {
            let conn = store.conn.lock().unwrap();
            let json = serde_json::to_string(&vec![injected, typed.clone()]).unwrap();
            conn.execute(
                "UPDATE agents SET recent_prompts = ?2 WHERE id = ?1",
                params![id.as_str(), json],
            )
            .unwrap();
        }
        assert_eq!(
            store.get_agent(&id).unwrap().unwrap().recent_prompts,
            vec![typed.clone()]
        );
        assert!(store.push_prompt(&id, &entry(99)).unwrap());
        assert_eq!(
            store.get_agent(&id).unwrap().unwrap().recent_prompts,
            vec![typed, entry(99)]
        );

        // No row, nothing recorded — and no error.
        assert!(!store
            .push_prompt(&AgentId("ghost".into()), &entry(1))
            .unwrap());
    }

    /// The Slack inbox keeps each message once, hands a backlog back
    /// oldest first from where it is asked, and knows the conversations
    /// and your threads a catch-up reads.
    #[test]
    fn the_slack_inbox_keeps_each_message_once_and_replays_in_order() {
        let store = Store::open_in_memory().unwrap();
        let event = |channel: &str, ts: &str, user: &str, thread: Option<&str>| {
            let mut e = serde_json::json!({"type": "message", "channel": channel,
                "channel_type": "im", "user": user, "text": "hi", "ts": ts});
            if let Some(thread) = thread {
                e["thread_ts"] = thread.into();
            }
            e
        };
        assert!(store
            .insert_slack_message(&event("D1", "100.000002", "U2", None))
            .unwrap());
        assert!(
            !store
                .insert_slack_message(&event("D1", "100.000002", "U2", None))
                .unwrap(),
            "once"
        );
        assert!(store
            .insert_slack_message(&event("C1", "90.000001", "U1", Some("80.0")))
            .unwrap());
        assert!(store
            .insert_slack_message(&event("D1", "110.000000", "U2", None))
            .unwrap());
        assert!(!store
            .insert_slack_message(&serde_json::json!({"type": "message"}))
            .unwrap());

        let ts = |events: Vec<serde_json::Value>| -> Vec<String> {
            events
                .iter()
                .map(|e| e["ts"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            ts(store.slack_messages_since(None).unwrap()),
            ["90.000001", "100.000002", "110.000000"]
        );
        assert_eq!(
            ts(store.slack_messages_since(Some("95.0")).unwrap()),
            ["100.000002", "110.000000"]
        );
        assert_eq!(
            store.slack_channels_since(0.0).unwrap(),
            vec![
                ("D1".to_string(), "im".to_string()),
                ("C1".into(), "im".into())
            ]
        );
        assert_eq!(
            store.slack_threads_of("U1", 0.0).unwrap(),
            vec![("C1".to_string(), "80.0".to_string())]
        );
        assert!(store.slack_listened().unwrap().is_none());
        store.set_slack_listened(5).unwrap();
        store.set_slack_listened(7).unwrap();
        assert_eq!(store.slack_listened().unwrap(), Some(7));
        assert_eq!(store.prune_slack_inbox(now_ms() + 1).unwrap(), 3);
    }
}
