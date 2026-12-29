pub mod agent_run;
pub mod answer;
pub mod attach;
pub mod away;
pub mod checkin;
pub mod claude_bg;
pub mod config;
pub mod containers;
pub mod continue_on;
pub mod env_links;
pub mod factory;
pub mod git;
pub mod hooks;
pub mod lifecycle;
pub mod link_shim;
pub mod listeners;
#[cfg(target_os = "macos")]
mod macos;
pub mod metrics;
pub mod open_files;
pub mod phone;
pub mod plan_glance;
pub mod power;
pub mod pr_scope;
pub mod prompt_history;
pub mod pty;
pub mod registry;
pub mod relocate;
pub mod server;
pub mod session_model;
pub mod session_title;
pub mod sibling;
pub mod slack;
pub mod spare;
pub mod stacks;
pub mod status;
pub mod stay_awake;
pub mod store;
pub mod transcript;

/// How long boot waits before starting again the runs a restart cut off:
/// the last daemon's runs may still be running their own exit traps.
const RESUME_RUNS_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

use anyhow::{bail, Context, Result};
use orion_core::{env, paths};

/// Floor on any env-tunable loop period: the overrides exist to make tests
/// fast, and a zero or near-zero tick would just spin the daemon.
const MIN_TICK_MS: u64 = 50;

/// The WORKTREE SYNC's pace while a client is connected to show what it
/// finds, and with none or while you are away: then nobody is reading the
/// rows, and a reconnecting client asks for a pass of its own as it
/// arrives.
const WORKTREE_SYNC_WATCHED_MS: u64 = 2_000;
const WORKTREE_SYNC_UNWATCHED_MS: u64 = 60_000;

/// How long the WORKTREE SYNC sleeps before its next probe: `fast` while
/// a client is connected and you are at the desk, else `slow`.
fn worktree_sync_wait(
    clients: bool,
    away: bool,
    fast: std::time::Duration,
    slow: std::time::Duration,
) -> std::time::Duration {
    match clients && !away {
        true => fast,
        false => slow,
    }
}

/// A loop period from an env override's value: unset or unparseable falls
/// back to `default_ms`, and nothing goes below [`MIN_TICK_MS`].
fn env_period_ms(value: Option<&str>, default_ms: u64) -> u64 {
    value
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default_ms)
        .max(MIN_TICK_MS)
}

/// The ticker for a background loop whose period the env var `var` may
/// override (see [`env_period_ms`]).
fn env_interval(var: &str, default_ms: u64) -> tokio::time::Interval {
    let period = env_period_ms(std::env::var(var).ok().as_deref(), default_ms);
    tokio::time::interval(std::time::Duration::from_millis(period))
}

/// Entry point for the daemon process (already detached by the launcher,
/// or running with --foreground).
pub fn run_daemon() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(serve())
}

async fn serve() -> Result<()> {
    let Some(lock) = lifecycle::PidfileLock::try_acquire()? else {
        bail!("another orion daemon is already running");
    };
    // Shared with the refresh loop below, and held here until the socket is
    // gone: a new daemon must not take the lock while this one still has a
    // socket path to unlink.
    let lock = std::sync::Arc::new(std::sync::Mutex::new(lock));
    // Record which build this daemon runs so installers can tell an
    // up-to-date daemon from a stale one (`orion _stale-daemon-note`).
    let buildstamp = lifecycle::write_buildstamp();

    let sock = paths::socket_path();
    lifecycle::unlink_stale_socket(&sock);
    let listener = tokio::net::UnixListener::bind(&sock)
        .with_context(|| format!("bind {}", sock.display()))?;
    tracing::info!(pid = std::process::id(), socket = %sock.display(), "orion daemon listening");

    // The Claude accounts set up now: the rows migration 33 moves onto
    // Claude with their account beside.
    let accounts = orion_core::harness::account_ids(&config::Config::load().claude_accounts);
    let store = std::sync::Arc::new(store::Store::open(&paths::db_path(), &accounts)?);
    // Agents persisted as live had their PTYs die with the previous daemon.
    // They are resumed below, once the daemon can spawn.
    let interrupted = match store.sweep_disconnected() {
        Ok(swept) => {
            if !swept.is_empty() {
                tracing::info!(
                    count = swept.len(),
                    "boot sweep: marked orphaned agents disconnected"
                );
            }
            swept
        }
        Err(e) => {
            tracing::warn!(error = %e, "boot sweep failed");
            Vec::new()
        }
    };

    // WORKTREE RELOCATION: checkouts still in an old `<repo>-worktrees`
    // folder move into `.orion-worktrees/<repo>` now, while no session runs
    // in them — the last daemon's died with it, and nothing respawns until
    // the resume below.
    // A DEV INSTANCE's checkouts are the real daemon's: moving them here
    // left the real one with two rows for each, its sessions on the old
    // path and the work on the new.
    let relocation_note = if env::dev_instance() {
        None
    } else {
        relocate::relocate_legacy_worktrees(&store).await
    };

    // Hook receiver: loopback HTTP endpoint the claude hook one-liners hit.
    // It shares the store to answer UserPromptSubmit hooks with the
    // auto-title instruction while a session is still untitled.
    let (hook_env, mut hook_rx, mut touch_rx) = hooks::start_hook_server(store.clone()).await?;
    tracing::info!(port = hook_env.port, "hook receiver listening");

    let daemon = registry::Daemon::new(store, hook_env);
    // Before anything spawns: every agent PTY's `BROWSER` names it.
    if let Some(shim) = link_shim::install() {
        let _ = daemon.link_shim.set(shim);
    }
    if let Some(note) = relocation_note {
        tracing::info!("{note}");
        daemon.boot_notes.lock().unwrap().push(note);
    }

    // Writes outside a session's own checkout, into the visit book.
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            loop {
                let touch = tokio::select! {
                    biased;
                    _ = daemon.shutdown.cancelled() => break,
                    touch = touch_rx.recv() => touch,
                };
                let Some(touch) = touch else { break };
                let daemon = daemon.clone();
                // Store reads and path canonicalizing: off the runtime.
                let _ = tokio::task::spawn_blocking(move || daemon.note_touch(&touch)).await;
            }
        });
    }

    // Drain hook events into the status machines; a payload that reports a
    // cwd inside another worktree of the same project re-homes the agent row.
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            loop {
                // Stops at shutdown, ahead of `kill_all`: the hooks the
                // dying CLIs fire must not overwrite the mid-turn status
                // the next daemon's boot sweep resumes from.
                let delivery = tokio::select! {
                    biased;
                    _ = daemon.shutdown.cancelled() => break,
                    delivery = hook_rx.recv() => delivery,
                };
                let Some(hooks::HookDelivery {
                    agent_id,
                    event,
                    session_id,
                    cwd,
                    transcript,
                    prompt,
                    reason,
                }) = delivery
                else {
                    break;
                };
                let captures_session = event.captures_session();
                // Where the transcript is, before the status it may turn
                // red: the phone bridge reads the last response off it the
                // moment that `StatusChanged` goes out.
                if let Some(transcript) = &transcript {
                    daemon.note_transcript(&agent_id, transcript.clone());
                }
                daemon.apply_hook_event_with(&agent_id, event.clone(), session_id.clone(), reason);
                // The prompt itself, for the row's RECENT PROMPTS. After
                // the status step so the row it upserts already reads
                // `running`.
                if let Some(text) = prompt {
                    daemon.record_prompt(&agent_id, text);
                }
                // Claude's own session name (`/rename`) rides no hook, but
                // every payload says where it is persisted: remember that
                // (above) for the window-title path, and read it at a
                // session's start and at each turn's edges. Not on every
                // tool event: each read is a sidecar or a 64 KB transcript
                // tail, and a rename between turns shows up as the PTY's
                // window title anyway (`Daemon::on_pty_title`).
                if transcript.is_some() && syncs_title(&event) {
                    daemon.sync_claude_title(&agent_id);
                }
                if let Some(cwd) = &cwd {
                    daemon.reparent_agent_by_cwd(
                        &agent_id,
                        cwd,
                        session_id.as_deref(),
                        captures_session,
                    );
                }
                // A `orion worktree` relocation waits for the turn to end.
                // After the reparent on purpose: this turn's final payload
                // still carries the old checkout's cwd, which must be seen
                // (and ignored) while the relocation is still pending.
                daemon.complete_pending_move(&agent_id, &event);
            }
        });
    }

    // Sessions the restart cut off mid-turn carry on without waiting for
    // someone to attach and type "continue".
    daemon.resume_interrupted(interrupted);
    // Stacks the restart cut off come back up, as the sessions do; a stop
    // it cut off is finished, a moment later ([`RESUME_RUNS_DELAY`]).
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            tokio::time::sleep(RESUME_RUNS_DELAY).await;
            daemon.resume_runs();
        });
    }

    // Learn which agent CLIs are installed before anyone asks, so a create
    // that has to refuse ("codex was not found on your PATH") answers at once
    // instead of stalling on a login-shell probe.
    {
        let daemon = daemon.clone();
        tokio::spawn(async move { daemon.warm_cli_probes().await });
    }

    // Deferred-finish recheck (held Stops drain to finished after grace).
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = daemon.shutdown.cancelled() => break,
                    _ = interval.tick() => daemon.tick_status_machines(),
                }
            }
        });
    }

    // Idle-session reaper: kill PTYs in worktrees no client is looking at
    // once they age past `config::SESSION_IDLE_TIMEOUT` (bounds what prewarmed and
    // walked-away-from sessions cost). Every minute: against a fifteen-
    // minute timeout a sweep each 15 s bought nothing but probes. Its own
    // loop so tests can speed the sweep up without touching the
    // status-machine cadence.
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let mut interval = env_interval(env::IDLE_REAP_MS, 60_000);
            loop {
                tokio::select! {
                    _ = daemon.shutdown.cancelled() => break,
                    _ = interval.tick() => daemon.reap_idle_sessions(),
                }
            }
        });
    }

    // Worktrees created, removed, or re-checked-out outside orion (an agent
    // running `git worktree add`, a manual `git checkout` on the root) should
    // show up without a restart. A cheap mtime probe over the git files those
    // operations touch gates the full `git worktree list` reconcile; the
    // first pass also runs one boot-time sync per project. Every 2 s while
    // a client is connected to see the change, every minute with none or
    // while you are away — and at once when one connects
    // ([`worktree_sync_wait`]).
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let override_ms = std::env::var(env::WORKTREE_SYNC_MS).ok();
            let fast = std::time::Duration::from_millis(env_period_ms(
                override_ms.as_deref(),
                WORKTREE_SYNC_WATCHED_MS,
            ));
            // A test's override paces both: it has no client to wait for.
            let slow = match override_ms {
                Some(_) => fast,
                None => std::time::Duration::from_millis(WORKTREE_SYNC_UNWATCHED_MS),
            };
            let mut first = true;
            let mut seen: std::collections::HashMap<orion_core::ProjectId, std::time::SystemTime> =
                std::collections::HashMap::new();
            // Each failing project's last error: said once, again only
            // when it changes, so a project whose folder is gone doesn't
            // write a warning every tick for as long as it stays gone.
            let mut failing: std::collections::HashMap<orion_core::ProjectId, String> =
                std::collections::HashMap::new();
            loop {
                if !first {
                    let wait = worktree_sync_wait(
                        daemon.stacks.watched(),
                        daemon.away.is_away(),
                        fast,
                        slow,
                    );
                    tokio::select! {
                        _ = daemon.shutdown.cancelled() => break,
                        _ = tokio::time::sleep(wait) => {}
                        _ = daemon.stacks.client_arrived() => {}
                    }
                }
                first = false;
                let Ok((projects, _, _, _)) = daemon.store.load_tree() else {
                    continue;
                };
                seen.retain(|id, _| projects.iter().any(|p| &p.id == id));
                failing.retain(|id, _| projects.iter().any(|p| &p.id == id));
                for project in projects {
                    // An unreadable probe is not a fingerprint: caching it
                    // would compare equal on every later tick and retire the
                    // project from syncing for the life of the daemon. Only a
                    // stamp we actually read can gate the skip.
                    let stamp = worktree_probe_stamp(&project.repo_path);
                    if stamp.is_some() && seen.get(&project.id) == stamp.as_ref() {
                        continue;
                    }
                    // The stamp is only recorded on success, so a failed
                    // sync (repo briefly locked, git missing) retries.
                    // A project whose folder is gone has nothing to sync:
                    // no git runs for it until the folder is back.
                    let synced = match project.repo_path.exists() {
                        true => daemon.sync_project_worktrees(&project).await,
                        false => Err(anyhow::anyhow!(
                            "its folder {} is gone; remove the project, or put the folder back",
                            project.repo_path.display()
                        )),
                    };
                    if note_sync_failure(&mut failing, &project.id, synced.as_ref().err()) {
                        if let Err(e) = &synced {
                            tracing::warn!(project = %project.name, error = %e, "worktree sync failed");
                        }
                    }
                    if synced.is_ok() {
                        match stamp {
                            Some(stamp) => {
                                seen.insert(project.id.clone(), stamp);
                            }
                            None => {
                                seen.remove(&project.id);
                            }
                        }
                    }
                }
            }
        });
    }

    // SPARE WORKTREES: the warm next worktree of each project in use, cut,
    // kept and taken away on their own tick (see `spare`) — the ones the
    // last daemon left kept or cleared first. Not in a DEV INSTANCE: its
    // spares would be cut in the real repos, and its boot sweep would
    // remove the real daemon's.
    if !env::dev_instance() {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            daemon.sweep_spares_at_boot().await;
            let mut interval = env_interval(env::SPARE_TICK_MS, 30_000);
            // A tick that ran long (a fetch, an install's removal) is not
            // made up for with a burst of them.
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = daemon.shutdown.cancelled() => break,
                    _ = interval.tick() => {}
                }
                daemon.tend_spares().await;
            }
        });
    }

    // STACK STATUS: whether each checkout's stack is up, starting,
    // stopping or down, for the band's `⬡` and the run line.
    {
        let daemon = daemon.clone();
        let interval = env_interval(env::STACK_POLL_MS, 3_000);
        tokio::spawn(stacks::watch(daemon, interval));
    }

    // Claude's `/model` rides no hook either, but the switch lands in the
    // transcript at once: a size probe over the transcripts the hooks named
    // gates reading what each one appended (see `session_model`).
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            let mut offsets = session_model::TranscriptOffsets::new();
            loop {
                tokio::select! {
                    _ = daemon.shutdown.cancelled() => break,
                    _ = interval.tick() => daemon.sweep_claude_models(&mut offsets),
                }
            }
        });
    }

    // PHONE BRIDGE: Slack's socket (`slack`), whether you are away
    // (`away`), and the DMs a waiting session sends while you are
    // (`phone`). With no Slack tokens saved, only the away
    // reading does, for STAY AWAKE.
    tokio::spawn(slack::run(daemon.clone()));
    // A Mac an earlier daemon was keeping awake is this one's to let sleep.
    daemon.resume_awake();
    tokio::spawn(away::watch(daemon.clone(), away::pace()));
    tokio::spawn(phone::watch(daemon.clone()));
    // A restart swept red rows to disconnected and resumed them before the
    // bridge could hear it: their messages close once Slack signs in.
    tokio::spawn({
        let daemon = daemon.clone();
        async move { daemon.phone_close_stale_once_signed_in().await }
    });

    // Keep the pidfile and buildstamp from aging out of a /tmp runtime dir
    // (see `PidfileLock::refresh`).
    {
        let daemon = daemon.clone();
        let lock = lock.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(lifecycle::RUNTIME_FILE_REFRESH);
            loop {
                tokio::select! {
                    _ = daemon.shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        let owned = lock.lock().is_ok_and(|mut lock| lock.refresh());
                        if let (true, Some(stamp)) = (owned, &buildstamp) {
                            lifecycle::rewrite_buildstamp(stamp);
                        }
                    }
                }
            }
        });
    }

    // SIGTERM/SIGINT → clean shutdown.
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("install SIGTERM handler");
            let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .expect("install SIGINT handler");
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
            tracing::info!("signal received; shutting down");
            daemon.shutdown.cancel();
        });
    }

    server::accept_loop(daemon.clone(), listener).await;

    // Cleanup: kill PTYs, remove the socket. (Status persistence joins in
    // phase 4/5 when the store exists.)
    daemon.kill_all();
    let _ = std::fs::remove_file(&sock);
    drop(lock);
    tracing::info!("daemon exited cleanly");
    Ok(())
}

/// Whether hook `event` is one the CLAUDE TITLE SYNC reads the persisted
/// session name on: a session's start and a turn's two ends.
fn syncs_title(event: &status::HookEvent) -> bool {
    matches!(
        event,
        status::HookEvent::SessionStart { .. }
            | status::HookEvent::UserPromptSubmit
            | status::HookEvent::Stop
    )
}

/// Latest mtime across the git files a worktree change touches: the
/// `.git/worktrees` registry (add/remove/prune), each linked checkout's
/// `HEAD` (branch switch inside it), and the root `.git/HEAD` (branch
/// switch on the main checkout). Any of these moving forward means the
/// stored rows may be stale.
fn worktree_probe_stamp(repo_path: &std::path::Path) -> Option<std::time::SystemTime> {
    let git_dir = git_common_dir(repo_path)?;
    let mtime = |p: std::path::PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let mut stamps: Vec<std::time::SystemTime> = Vec::new();
    stamps.extend(mtime(git_dir.join("HEAD")));
    stamps.extend(mtime(git_dir.join("worktrees")));
    if let Ok(dir) = std::fs::read_dir(git_dir.join("worktrees")) {
        for entry in dir.flatten() {
            stamps.extend(mtime(entry.path().join("HEAD")));
        }
    }
    stamps.into_iter().max()
}

/// The `.git` holding the repo's shared HEAD and per-worktree HEADs — the
/// files the probe above watches.
///
/// `<checkout>/.git` is that directory in a normal checkout, but in a linked
/// worktree it is a `gitdir:` file pointing at `<repo>/.git/worktrees/<name>`,
/// whose own `commondir` points back at the shared `.git`. Following both is
/// what lets a project rooted at a worktree (one added with `orion add` from
/// inside one) probe anything at all: joining `HEAD` onto a *file* reads
/// nothing, and a stamp that is always `None` compares equal to itself on
/// every tick, so the sync would never run again after the first.
pub(crate) fn git_common_dir(repo_path: &std::path::Path) -> Option<std::path::PathBuf> {
    let dot_git = repo_path.join(".git");
    let git_dir = if std::fs::metadata(&dot_git).ok()?.is_dir() {
        dot_git
    } else {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        rebase_on(repo_path, text.trim().strip_prefix("gitdir:")?.trim())
    };
    // A worktree gitdir has no HEAD history of the repo; `commondir` is the
    // hop back to the `.git` that does. A normal checkout has no such file.
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        // git writes that hop relatively (`../..`), so the join keeps the
        // parent components; canonicalizing folds them away, which is what
        // makes the two checkouts of one repo answer with the same path
        // rather than two spellings of it.
        Ok(common) => rebase_on(&git_dir, common.trim()),
        Err(_) => git_dir,
    };
    Some(std::fs::canonicalize(&common).unwrap_or(common))
}

/// Git writes these pointers as either an absolute path or one relative to the
/// file that carries them.
fn rebase_on(base: &std::path::Path, target: &str) -> std::path::PathBuf {
    let target = std::path::PathBuf::from(target);
    if target.is_absolute() {
        target
    } else {
        base.join(target)
    }
}

/// Record `project`'s worktree sync outcome in `failing`: true when its
/// failure is news — the first, or a different error from the last —
/// and so worth a warning; a success clears it.
fn note_sync_failure(
    failing: &mut std::collections::HashMap<orion_core::ProjectId, String>,
    project: &orion_core::ProjectId,
    error: Option<&anyhow::Error>,
) -> bool {
    let Some(error) = error else {
        failing.remove(project);
        return false;
    };
    let said = format!("{error:#}");
    failing.insert(project.clone(), said.clone()).as_ref() != Some(&said)
}

#[cfg(test)]
mod period_tests {
    use super::*;

    #[test]
    fn a_sync_failure_is_said_once_until_it_changes_or_clears() {
        let mut failing = std::collections::HashMap::new();
        let id = orion_core::ProjectId("p".into());
        let gone = anyhow::anyhow!("fatal: cannot change to '/x': No such file or directory");
        assert!(
            note_sync_failure(&mut failing, &id, Some(&gone)),
            "the first is news"
        );
        assert!(
            !note_sync_failure(&mut failing, &id, Some(&gone)),
            "the same again is not"
        );
        let other = anyhow::anyhow!("index.lock exists");
        assert!(
            note_sync_failure(&mut failing, &id, Some(&other)),
            "a new error is"
        );
        assert!(
            !note_sync_failure(&mut failing, &id, None),
            "a success says nothing"
        );
        assert!(
            note_sync_failure(&mut failing, &id, Some(&gone)),
            "after a success it is news again"
        );
    }

    #[test]
    fn the_worktree_sync_is_quick_only_with_a_client_connected_and_you_there() {
        let (fast, slow) = (
            std::time::Duration::from_millis(WORKTREE_SYNC_WATCHED_MS),
            std::time::Duration::from_millis(WORKTREE_SYNC_UNWATCHED_MS),
        );
        assert_eq!(worktree_sync_wait(true, false, fast, slow).as_secs(), 2);
        assert_eq!(worktree_sync_wait(false, false, fast, slow).as_secs(), 60);
        assert_eq!(
            worktree_sync_wait(true, true, fast, slow).as_secs(),
            60,
            "away"
        );
    }

    #[test]
    fn the_title_is_read_at_a_sessions_start_and_a_turns_ends_only() {
        use status::HookEvent;
        assert!(syncs_title(&HookEvent::SessionStart { source: None }));
        assert!(syncs_title(&HookEvent::UserPromptSubmit));
        assert!(syncs_title(&HookEvent::Stop));
        assert!(!syncs_title(&HookEvent::PostToolUse {
            tool_name: Some("Edit".into()),
            subagent_id: None,
        }));
        assert!(!syncs_title(&HookEvent::PreToolUse {
            tool_name: Some("Bash".into()),
            subagent_id: None,
        }));
        assert!(!syncs_title(&HookEvent::Notification {
            notification_type: None
        }));
    }

    #[test]
    fn env_period_ms_defaults_parses_and_floors() {
        assert_eq!(env_period_ms(None, 15_000), 15_000, "unset → default");
        assert_eq!(
            env_period_ms(Some("soon"), 15_000),
            15_000,
            "garbage → default"
        );
        assert_eq!(
            env_period_ms(Some("-5"), 2_000),
            2_000,
            "negative → default"
        );
        assert_eq!(
            env_period_ms(Some("10"), 15_000),
            MIN_TICK_MS,
            "too fast → floor"
        );
        assert_eq!(env_period_ms(Some("200"), 15_000), 200);
        // The floor applies to the default too — a caller can't dodge it.
        assert_eq!(env_period_ms(None, 1), MIN_TICK_MS);
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    fn git_in(repo: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The sync only runs when this probe reports a change. A linked worktree
    /// keeps a `gitdir:` *file* where a checkout keeps a directory, so the
    /// probe used to read nothing there and answer `None` on every tick —
    /// equal to itself, so a project rooted at a worktree synced once at boot
    /// and never again. Both shapes must land on the same shared `.git`.
    #[test]
    fn probe_follows_a_linked_worktrees_gitdir_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        let feat = root.join("repo-worktrees").join("feat");
        git_in(
            &repo,
            &["worktree", "add", &feat.to_string_lossy(), "-b", "feat"],
        );

        assert_eq!(
            git_common_dir(&feat),
            git_common_dir(&repo),
            "both checkouts probe the repo's shared .git"
        );
        let stamp = worktree_probe_stamp(&feat);
        assert!(stamp.is_some(), "a worktree-rooted project has a stamp");
        assert_eq!(
            stamp,
            worktree_probe_stamp(&repo),
            "and it is the same fingerprint the repo's own checkout reports"
        );
    }

    /// A directory that is not a checkout at all has no fingerprint. The sync
    /// loop must never cache that: `None` compares equal to itself forever.
    #[test]
    fn probe_has_no_stamp_outside_a_repo() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(worktree_probe_stamp(tmp.path()), None);
    }
}
