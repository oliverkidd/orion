//! End-to-end daemon tests over the real IPC surface: entity CRUD, PTY
//! attach/detach with scrollback replay, git worktree ops, and persistence
//! across a daemon restart.

use orion_core::codec::{read_frame, write_frame};
use orion_core::env;
use orion_core::{
    AgentKind, ClientRequest, Entity, EntityId, ServerEvent, SessionRef, PROTOCOL_VERSION,
};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::UnixStream;

/// How long a daemon reply or broadcast may take to arrive.
const EVENT_TIMEOUT: Duration = Duration::from_secs(5);
/// Same, for events that wait on a PTY child (spawn, exit, hook round-trip).
const SLOW_TIMEOUT: Duration = Duration::from_secs(10);
/// Same, for chains of several respawns.
const SPAWN_CHAIN_TIMEOUT: Duration = Duration::from_secs(20);
/// Sleep between polls of the filesystem or a counter.
const POLL_STEP: Duration = Duration::from_millis(50);

struct TestEnv {
    tmp: tempfile::TempDir,
    runtime_dir: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let runtime_dir = tmp.path().join("rt");
        Self { tmp, runtime_dir }
    }

    fn sock(&self) -> PathBuf {
        self.runtime_dir.join("daemon.sock")
    }

    /// The `orion` binary under test, pointed at this env's runtime and
    /// data dirs — the base every daemon spawn and one-shot CLI run shares.
    fn cli(&self) -> std::process::Command {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_orion"));
        cmd.env(env::RUNTIME_DIR, &self.runtime_dir)
            .env(env::DATA_DIR, self.tmp.path().join("data"))
            .env(env::STAY_AWAKE, "0"); // never this machine's own sleep
        cmd
    }

    fn spawn_daemon(&self) -> DaemonProc {
        self.spawn_daemon_with_agent_cmd("/bin/sh") // no real claude in tests
    }

    fn spawn_daemon_with_agent_cmd(&self, agent_cmd: &str) -> DaemonProc {
        self.spawn_daemon_with(agent_cmd, &[])
    }

    fn spawn_daemon_with(&self, agent_cmd: &str, envs: &[(&str, &str)]) -> DaemonProc {
        self.spawn_daemon_in(Path::new("/bin/sh"), Some(agent_cmd), envs)
    }

    /// Daemon with no `ORION_AGENT_CMD` override, so agent spawns take the
    /// real login-shell path, and `$SHELL` set to `shell`. Lets a test decide
    /// what the daemon can find on PATH.
    fn spawn_daemon_with_shell(&self, shell: &Path) -> DaemonProc {
        self.spawn_daemon_in(shell, None, &[])
    }

    fn spawn_daemon_in(
        &self,
        shell: &Path,
        agent_cmd: Option<&str>,
        envs: &[(&str, &str)],
    ) -> DaemonProc {
        let mut cmd = self.cli();
        cmd.args(["daemon", "--foreground"])
            .env("SHELL", shell)
            .env(env::WORKTREE_SYNC_MS, "100") // fast external-worktree pickup
            .env(env::SLACK_TOKENS, "off") // never the machine's real Slack; a test's own wins below
            .env(env::NO_CHECKIN, "1") // the phone answers directly; a test can remove it below
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match agent_cmd {
            Some(agent_cmd) => cmd.env(env::AGENT_CMD, agent_cmd),
            None => cmd.env_remove(env::AGENT_CMD),
        };
        for (k, v) in envs {
            match *v {
                UNSET => cmd.env_remove(k),
                v => cmd.env(k, v),
            };
        }
        DaemonProc(cmd.spawn().unwrap())
    }

    /// A `$SHELL` that answers `-l -i -c` but sees no agent CLI on PATH.
    fn blind_shell(&self) -> PathBuf {
        let path = self.tmp.path().join("blind-shell.sh");
        std::fs::write(
            &path,
            "#!/bin/sh\nPATH=/usr/bin:/bin\nexport PATH\nexec /bin/sh -c \"$4\"\n",
        )
        .unwrap();
        make_executable(&path);
        path
    }

    /// Write the daemon's `config.json` (read from `ORION_DATA_DIR`)
    /// before boot.
    fn write_config(&self, json: &str) {
        let data = self.tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("config.json"), json).unwrap();
    }

    /// A committed git repo to act as the project.
    fn make_repo(&self) -> PathBuf {
        let repo = self.tmp.path().join("repo");
        make_repo_at(&repo);
        repo
    }
}

/// A daemon spawned for one test, killed when the test's scope ends.
///
/// Without this, a test that panics before its closing `Shutdown` — a failed
/// assertion, a timeout — leaks its `orion daemon --foreground`. Nothing
/// reaps it: it detaches from the test binary and outlives the whole `cargo
/// test` run. They pile up across days of development, and dozens of them
/// holding watchers and fds starve *later* runs' daemons, which surfaces as
/// every test in the file failing with "daemon socket never appeared" —
/// an error that points nowhere near the actual cause.
struct DaemonProc(std::process::Child);

impl std::ops::Deref for DaemonProc {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for DaemonProc {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for DaemonProc {
    fn drop(&mut self) {
        // Already exited (the clean path: `Shutdown` + `wait_for_exit`).
        // Checking matters — `Child::kill` on a reaped child is an error
        // rather than a signal to whatever now owns that recycled pid, but
        // there is nothing to do here either way.
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        // SIGTERM, not SIGKILL: the daemon's handler runs the same clean
        // shutdown as `Shutdown`, taking its PTY children down with it.
        // SIGKILL would leave those orphaned instead.
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .stderr(std::process::Stdio::null())
            .status();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn connect(sock: &Path) -> UnixStream {
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        match UnixStream::connect(sock).await {
            Ok(s) => return s,
            Err(_) if tokio::time::Instant::now() < deadline => tokio::time::sleep(POLL_STEP).await,
            Err(e) => panic!("daemon socket never appeared: {e}"),
        }
    }
}

async fn handshake(stream: &mut UnixStream) {
    write_frame(
        stream,
        &ClientRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .await
    .unwrap();
    match read_frame::<ServerEvent, _>(stream).await.unwrap() {
        Some(ServerEvent::HelloOk { .. }) => {}
        other => panic!("bad handshake reply: {other:?}"),
    }
}

/// Collect events until `pred` says done (returns all seen events).
async fn read_events_until(
    stream: &mut UnixStream,
    timeout: Duration,
    mut pred: impl FnMut(&[ServerEvent]) -> bool,
) -> Vec<ServerEvent> {
    let mut seen = Vec::new();
    let ok = tokio::time::timeout(timeout, async {
        loop {
            match read_frame::<ServerEvent, _>(stream).await.unwrap() {
                Some(ev) => {
                    seen.push(ev);
                    if pred(&seen) {
                        return;
                    }
                }
                None => panic!("daemon closed connection early"),
            }
        }
    })
    .await;
    assert!(ok.is_ok(), "timed out waiting for events; saw: {seen:#?}");
    seen
}

fn find_ack(events: &[ServerEvent], want_req: u64) -> Option<&ServerEvent> {
    events.iter().find(|e| {
        matches!(e, ServerEvent::Ack { req_id, .. } if *req_id == want_req)
            || matches!(e, ServerEvent::Error { req_id: Some(r), .. } if *r == want_req)
    })
}

fn collected_output(events: &[ServerEvent]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in events {
        match e {
            ServerEvent::Scrollback { data, .. } | ServerEvent::Output { data, .. } => {
                out.extend_from_slice(data)
            }
            _ => {}
        }
    }
    out
}

#[tokio::test]
async fn full_crud_attach_and_restart_persistence() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let events = subscribe(&mut c).await;
    match &events[0] {
        ServerEvent::Snapshot { projects, .. } => assert!(projects.is_empty()),
        other => panic!("expected snapshot first, got {other:?}"),
    }

    // ---- AddProject: creates project + main worktree row ----
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        find_ack(evs, 1).is_some()
            && evs.iter().any(|e| {
                matches!(
                    e,
                    ServerEvent::EntityUpserted {
                        entity: Entity::Worktree(_)
                    }
                )
            })
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Project(project_id)),
        ..
    } = find_ack(&events, 1).unwrap()
    else {
        panic!("AddProject failed: {events:#?}");
    };
    let project_id = project_id.clone();
    let main_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.is_main => Some(w.clone()),
            _ => None,
        })
        .expect("main worktree upsert");
    assert_eq!(main_worktree.branch, "main");

    // ---- CreateTerminal + attach + echo through the PTY ----
    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            req_id: 2,
            worktree: main_worktree.id.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let term_id = term_id.clone();

    let sref = SessionRef::Terminal(term_id);
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    let marker = "orion_e2e_marker_4519";
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: format!("echo {marker}; pwd\n").into_bytes(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        let text = String::from_utf8_lossy(&collected_output(evs)).into_owned();
        text.matches(marker).count() >= 2
    })
    .await;
    // The shell runs in the worktree directory.
    let text = String::from_utf8_lossy(&collected_output(&events)).into_owned();
    assert!(
        text.contains("repo"),
        "terminal cwd should be the worktree: {text}"
    );

    // ---- CreateAgent (ORION_AGENT_CMD=/bin/sh stands in for claude) ----
    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 3,
            worktree: main_worktree.id.clone(),
            name: "agent-1".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 3).is_some()).await;
    assert!(
        matches!(
            find_ack(&events, 3),
            Some(ServerEvent::Ack {
                created: Some(EntityId::Agent(_)),
                ..
            })
        ),
        "CreateAgent failed: {events:#?}"
    );

    // ---- CreateWorktree: real `git worktree add` on disk ----
    write_frame(
        &mut c,
        &ClientRequest::CreateWorktree {
            req_id: 4,
            project: project_id.clone(),
            branch: "feature-x".into(),
            base: None,
            existing: false,
            launch: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        find_ack(evs, 4).is_some()
            && evs.iter().any(|e| {
                matches!(e, ServerEvent::EntityUpserted { entity: Entity::Worktree(w) } if w.branch == "feature-x")
            })
    })
    .await;
    let ServerEvent::Ack {
        created: Some(EntityId::Worktree(feature_wt_id)),
        ..
    } = find_ack(&events, 4).unwrap()
    else {
        panic!("CreateWorktree failed: {events:#?}");
    };
    let feature_wt_id = feature_wt_id.clone();
    let feature_wt_path = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.id == feature_wt_id => Some(w.path.clone()),
            _ => None,
        })
        .expect("worktree upsert carries its path");
    assert!(feature_wt_path.exists(), "worktree dir created on disk");

    // ---- DeleteWorktree removes it from disk ----
    write_frame(
        &mut c,
        &ClientRequest::DeleteWorktree {
            req_id: 5,
            id: feature_wt_id.clone(),
            force: true,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| find_ack(evs, 5).is_some()).await;
    assert!(
        matches!(find_ack(&events, 5), Some(ServerEvent::Ack { .. })),
        "DeleteWorktree failed: {events:#?}"
    );
    assert!(!feature_wt_path.exists(), "worktree dir removed from disk");

    // ---- restart: tree persists, boot sweep marks nothing (agents fresh) ----
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);

    let mut daemon2 = env.spawn_daemon();
    let mut c2 = connect(&env.sock()).await;
    handshake(&mut c2).await;
    write_frame(&mut c2, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c2, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let ServerEvent::Snapshot {
        projects,
        worktrees,
        agents,
        terminals,
        ..
    } = &events[0]
    else {
        panic!("expected snapshot");
    };
    assert_eq!(projects.len(), 1, "project persisted");
    assert_eq!(worktrees.len(), 1, "only main worktree remains");
    assert_eq!(agents.len(), 1, "agent persisted");
    assert_eq!(agents[0].name, "agent-1");
    assert_eq!(terminals.len(), 1, "terminal persisted");
    assert!(!agents[0].alive, "no PTY after restart until reattach");

    // Reattach the persisted terminal: lazy respawn, cwd still the worktree.
    let sref2 = SessionRef::Terminal(terminals[0].id.clone());
    write_frame(
        &mut c2,
        &ClientRequest::Attach {
            session: sref2.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    let marker2 = "orion_e2e_after_restart_8846";
    write_frame(
        &mut c2,
        &ClientRequest::Input {
            session: sref2,
            data: format!("echo {marker2}\n").into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c2, EVENT_TIMEOUT, |evs| {
        String::from_utf8_lossy(&collected_output(evs))
            .matches(marker2)
            .count()
            >= 2
    })
    .await;

    write_frame(&mut c2, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon2);
}

/// The daemon must answer a child's kitty-keyboard support query (nothing
/// else ever would — the child talks to a virtual terminal), track pushed
/// flags, and tell attached clients so they switch key encodings. This is
/// what makes Cmd/Option combos reach Claude Code.
#[tokio::test]
async fn kitty_keyboard_negotiation_passthrough() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 1).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Project(_)),
        ..
    } = find_ack(&events, 1).unwrap()
    else {
        panic!("AddProject failed: {events:#?}");
    };
    // AddProject's worktree upsert goes to subscribers only; fetch it via the DB
    // snapshot path instead: create the terminal against the main worktree id
    // that Subscribe would report. Simplest: subscribe now.
    let events = subscribe(&mut c).await;
    let worktree_id = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::Snapshot { worktrees, .. } => worktrees.first().map(|w| w.id.clone()),
            _ => None,
        })
        .expect("main worktree in snapshot");

    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            req_id: 2,
            worktree: worktree_id,
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let sref = SessionRef::Terminal(term_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 100,
            rows: 30,
        },
    )
    .await
    .unwrap();
    // Attach reports the child's current (legacy) flags right away.
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::KittyFlags { flags: 0, .. }))
    })
    .await;

    // The child queries support and reads the daemon's reply off its own
    // stdin — the same detection recipe Claude Code uses. `tr` makes the
    // reply greppable in plain text.
    let probe = "stty -icanon -echo min 0 time 20; printf '\\033[?u'; sleep 1; \
                 printf 'REPLY:'; dd bs=64 count=1 2>/dev/null | tr '\\033' 'E'; echo; stty sane\n";
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: probe.into(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains("REPLY:E[?0u")
    })
    .await;

    // Pushing flags reaches the attached client…
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: b"printf '\\033[>1u'\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::KittyFlags { flags: 1, .. }))
    })
    .await;

    // …survives a re-attach (fresh client learns the current mode)…
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 100,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::KittyFlags { .. }))
    })
    .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::KittyFlags { flags: 1, .. })),
        "re-attach must report the pushed flags: {events:#?}"
    );

    // …and popping restores legacy.
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: b"printf '\\033[<u'\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::KittyFlags { flags: 0, .. }))
    })
    .await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A child asking where its cursor is (`CSI 6 n`) is answered from the
/// daemon's own screen for the session, at the size the PTY has now. That
/// is the query crossterm's `cursor::position()` makes, and it timed out
/// after two seconds inside a orion terminal (#66).
#[tokio::test]
async fn cursor_position_query_is_answered_at_the_pty_size() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            req_id: 2,
            worktree: worktree.id.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let sref = SessionRef::Terminal(term_id.clone());

    // Park the cursor past the bottom-right corner (it clamps there), ask,
    // and read the reply back off stdin; `tr` makes it greppable.
    let probe = "stty -icanon -echo min 0 time 20; printf '\\033[999;999H\\033[6n'; sleep 1; \
                 printf 'REPLY:'; dd bs=64 count=1 2>/dev/null | tr '\\033' 'E'; echo; stty sane\n";
    // The first query builds the screen from the shell's output so far; the
    // re-attach at a new size must reach it.
    for (cols, rows) in [(100, 30), (120, 40)] {
        write_frame(
            &mut c,
            &ClientRequest::Attach {
                session: sref.clone(),
                from_seq: None,
                cols,
                rows,
            },
        )
        .await
        .unwrap();
        // The daemon applies the attach's resize before it reads the next
        // frame, so the probe cannot outrun it.
        write_frame(
            &mut c,
            &ClientRequest::Input {
                session: sref.clone(),
                data: probe.into(),
            },
        )
        .await
        .unwrap();
        let want = format!("REPLY:E[{rows};{cols}R");
        read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
            String::from_utf8_lossy(&collected_output(evs)).contains(&want)
        })
        .await;
    }

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// True end-to-end status detection: the agent PTY (a /bin/sh stand-in for
/// claude) uses its *injected* ORION_* env to curl the daemon's hook
/// endpoint, exactly like the installed claude hooks would — and the
/// subscribed client sees StatusChanged.
#[tokio::test]
async fn hook_post_from_agent_pty_drives_status() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    subscribe(&mut c).await;

    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted {
                    entity: Entity::Worktree(_)
                }
            )
        })
    })
    .await;
    let worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } => Some(w.clone()),
            _ => None,
        })
        .unwrap();

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "hooked".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    // Hook install happened at spawn: managed hooks exist in the worktree.
    let settings_path = repo.join(".claude/settings.local.json");
    assert!(settings_path.exists(), "hooks installed into worktree");
    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(settings["hooks"]["Stop"][0]["_orionManaged"]
        .as_bool()
        .unwrap());

    // Drive the shell inside the agent PTY to POST hooks with its own env.
    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let curl = |event: &str, body: &str| {
        format!(
            "curl -sS -m 3 -X POST -H \"Authorization: Bearer $ORION_API_TOKEN\" \
             -H 'Content-Type: application/json' -d '{body}' \
             \"$ORION_API_URL/api/hooks/claude?agentId=$ORION_AGENT_ID&hookEvent={event}\"\n"
        )
    };

    // UserPromptSubmit → running
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl(
                "UserPromptSubmit",
                r#"{"session_id":"sess-1","prompt":"fix the  login\nredirect"}"#,
            )
            .into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: orion_core::AgentStatus::Running, .. }
                if *agent == agent_id)
        })
    })
    .await;
    // …and the prompt itself lands on the row, condensed to one line, as
    // the RECENT PROMPTS upsert that follows the status change.
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id
                    && a.recent_prompts.iter().any(|p| p.text == "fix the login redirect"))
        })
    })
    .await;

    // Notification(permission_prompt) → needs_feedback
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl(
                "Notification",
                r#"{"session_id":"sess-1","notification_type":"permission_prompt"}"#,
            )
            .into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: orion_core::AgentStatus::NeedsFeedback, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // A foreign session's Stop is ignored…
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("Stop", r#"{"session_id":"someone-elses-claude"}"#).into_bytes(),
        },
    )
    .await
    .unwrap();
    // …while the owning session's Stop finishes the agent.
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("Stop", r#"{"session_id":"sess-1"}"#).into_bytes(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: orion_core::AgentStatus::Finished, .. }
                if *agent == agent_id)
        })
    })
    .await;
    // The foreign Stop must not have produced its own StatusChanged→Finished
    // before the NeedsFeedback→Finished one (i.e. exactly one Finished).
    let finished_count = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                ServerEvent::StatusChanged {
                    status: orion_core::AgentStatus::Finished,
                    ..
                }
            )
        })
        .count();
    assert_eq!(finished_count, 1, "foreign-session Stop must be ignored");

    // Session id was captured for --resume.
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    let mut daemon2 = env.spawn_daemon();
    let mut c2 = connect(&env.sock()).await;
    handshake(&mut c2).await;
    write_frame(&mut c2, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c2, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let ServerEvent::Snapshot { agents, .. } = &events[0] else {
        panic!()
    };
    assert_eq!(
        agents[0].session_id.as_deref(),
        Some("sess-1"),
        "session id persisted"
    );
    write_frame(&mut c2, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon2);
}

/// WAITING REASONS and ANSWERS end to end: a stand-in CLI posts the
/// `PreToolUse` hook Claude fires for an `AskUserQuestion`, `tool_input`
/// and all, then reads lines off its terminal. The `StatusChanged` into
/// red carries the question, `LastResponse` repeats it, and an
/// `Answer::Text` reaches the CLI as the question dialog's keystrokes: the
/// digit of its "Type something" row (one past the options), the words,
/// Enter.
#[tokio::test]
async fn a_question_hook_carries_its_reason_and_an_answer_types_into_the_dialog() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let payload = env.tmp.path().join("ask.json");
    std::fs::write(
        &payload,
        serde_json::json!({
            "session_id": "sess-1",
            "hook_event_name": "PreToolUse",
            "tool_name": "AskUserQuestion",
            "tool_input": {"questions": [{
                "question": "Which color do you like?",
                "header": "Color",
                "multiSelect": false,
                "options": [
                    {"label": "Red", "description": "Red"},
                    {"label": "Green", "description": "Green"}
                ]
            }]}
        })
        .to_string(),
    )
    .unwrap();
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ncurl -sS -m 3 -X POST -H \"Authorization: Bearer $ORION_API_TOKEN\" \
             -H 'Content-Type: application/json' --data-binary @'{}' \
             \"$ORION_API_URL/api/hooks/claude?agentId=$ORION_AGENT_ID&hookEvent=PreToolUse\" \
             >/dev/null\nwhile read line; do echo \"GOT:$line\"; done\n",
            payload.display()
        ),
    )
    .unwrap();
    make_executable(&script);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "asker", 2).await;
    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();

    let question = orion_core::WaitReason::Question {
        questions: vec![orion_core::Asked {
            question: "Which color do you like?".into(),
            header: "Color".into(),
            options: vec!["Red".into(), "Green".into()],
            multi: false,
            previews: false,
        }],
    };
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged {
                agent, status: orion_core::AgentStatus::NeedsFeedback, ..
            } if *agent == agent_id)
        })
    })
    .await;
    let reason = events.iter().find_map(|e| match e {
        ServerEvent::StatusChanged {
            status: orion_core::AgentStatus::NeedsFeedback,
            reason,
            ..
        } => Some(reason.clone()),
        _ => None,
    });
    assert_eq!(reason, Some(Some(question.clone())));

    // The same reason on request; no transcript, so nothing said.
    write_frame(
        &mut c,
        &ClientRequest::LastResponse {
            req_id: 3,
            id: agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::LastResponse { req_id: 3, .. }))
    })
    .await;
    let Some(ServerEvent::LastResponse { text, reason, .. }) = events
        .iter()
        .find(|e| matches!(e, ServerEvent::LastResponse { .. }))
    else {
        unreachable!()
    };
    assert_eq!((text, reason), (&None, &Some(question)));

    write_frame(
        &mut c,
        &ClientRequest::Answer {
            req_id: 4,
            id: agent_id.clone(),
            answer: orion_core::Answer::Text("purple".into()),
        },
    )
    .await
    .unwrap();
    let mut seen = Vec::new();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        seen = collected_output(evs);
        find_ack(evs, 4).is_some() && String::from_utf8_lossy(&seen).contains("GOT:3purple")
    })
    .await;
    assert!(
        matches!(find_ack(&events, 4), Some(ServerEvent::Ack { .. })),
        "{events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// cwd-based re-homing end to end: an agent created in the main checkout
/// posts a hook whose payload reports a cwd inside another worktree of the
/// same project (claude entered a worktree it created mid-conversation) —
/// the daemon re-homes the agent row there and broadcasts the upsert.
/// The cancel path. Claude Code fires NO hook when the user interrupts a
/// turn — `Stop` is documented not to run on a user interrupt, and the
/// `idle_prompt` notification that normally rescues a hookless turn end is
/// suppressed precisely because the user just pressed a key. What it does
/// still do is clear its OSC 9;4 progress bar, so orion reads busy/idle
/// straight off the PTY. This drives the whole path — raw bytes out of the
/// child, through the pump's scanner, into the status machine — with no HTTP
/// hook involved at all.
#[tokio::test]
async fn pty_progress_sequence_drives_status_without_any_hook() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "cancelled", 2).await;

    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();

    // Have the shell in the agent PTY emit exactly what Claude Code emits.
    // The command text is echoed back by the tty, which is the point: only
    // the real escape bytes may move the status, never a mention of them.
    // `\ddd` octal, not `\e` — POSIX printf, so this works under dash too.
    let emit = |state: &str| format!("printf '\\033]9;4;{state};\\007'\n").into_bytes();

    // Turn starts: progress goes indeterminate → running.
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: emit("3"),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: orion_core::AgentStatus::Running, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // User hits escape: the progress bar clears, and nothing else happens.
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: emit("0"),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: orion_core::AgentStatus::Finished, .. }
                if *agent == agent_id)
        })
    })
    .await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

#[tokio::test]
async fn hook_cwd_rehomes_agent_to_other_worktree() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    subscribe(&mut c).await;

    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted {
                    entity: Entity::Worktree(_)
                }
            )
        })
    })
    .await;
    let main_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } => Some(w.clone()),
            _ => None,
        })
        .unwrap();

    // A second worktree — the one the agent will "enter".
    write_frame(
        &mut c,
        &ClientRequest::CreateWorktree {
            req_id: 2,
            project: main_worktree.project_id.clone(),
            branch: "feat".into(),
            base: None,
            existing: false,
            launch: None,
        },
    )
    .await
    .unwrap();
    // The upsert broadcast and the Ack ride different channels — wait for
    // the upsert itself.
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Worktree(w) }
                if w.branch == "feat")
        })
    })
    .await;
    let feat_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.branch == "feat" => Some(w.clone()),
            _ => None,
        })
        .expect("feat worktree upsert");

    // Agent lives in the main checkout.
    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 3,
            worktree: main_worktree.id.clone(),
            name: "mover".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 3).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 3).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    // POST a hook from inside the agent PTY whose payload reports the feat
    // worktree as cwd — exactly what claude sends after entering it.
    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let body = format!(
        r#"{{"session_id":"sess-1","cwd":"{}"}}"#,
        feat_worktree.path.display()
    );
    let curl = format!(
        "curl -sS -m 3 -X POST -H \"Authorization: Bearer $ORION_API_TOKEN\" \
         -H 'Content-Type: application/json' -d '{body}' \
         \"$ORION_API_URL/api/hooks/claude?agentId=$ORION_AGENT_ID&hookEvent=UserPromptSubmit\"\n"
    );
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl.into_bytes(),
        },
    )
    .await
    .unwrap();

    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.worktree_id == feat_worktree.id)
        })
    })
    .await;
    assert!(
        events.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.worktree_id == feat_worktree.id)
        }),
        "agent re-homed to the worktree its hook cwd reported: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// CLAUDE TITLE SYNC end to end, with a /bin/sh standing in for claude:
/// the row's name reaches the CLI as the `UserPromptSubmit` reply's
/// `sessionTitle`, and a `/rename` inside the CLI — which fires no hook,
/// only rewrites the window title and the `custom-title.json` beside the
/// transcript the hooks named — retitles the row.
#[tokio::test]
async fn claude_session_title_and_row_name_stay_tied() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    subscribe(&mut c).await;

    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted {
                    entity: Entity::Worktree(_)
                }
            )
        })
    })
    .await;
    let worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } => Some(w.clone()),
            _ => None,
        })
        .unwrap();

    // A name typed at creation: settled, so it is due a push into Claude.
    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "Typed In Orion".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();
    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();

    // The transcript claude would report, in a dir this test controls.
    let transcripts = env.tmp.path().join("transcripts");
    std::fs::create_dir_all(&transcripts).unwrap();
    let transcript = transcripts.join("sess-1.jsonl");
    let body = format!(
        r#"{{"session_id":"sess-1","transcript_path":"{}"}}"#,
        transcript.display()
    );
    // The marker is split in the typed line (`D""ONE`) so the shell's echo
    // of the command can't satisfy the wait — only curl's finished reply.
    let curl = |marker: &str| {
        format!(
            "curl -sS -m 3 -X POST -H \"Authorization: Bearer $ORION_API_TOKEN\" \
             -H 'Content-Type: application/json' -d '{body}' \
             \"$ORION_API_URL/api/hooks/claude?agentId=$ORION_AGENT_ID&hookEvent=UserPromptSubmit\"; \
             echo {marker}\n"
        )
    };
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("REPLY-D\"\"ONE").into_bytes(),
        },
    )
    .await
    .unwrap();
    // orion → Claude: the reply hands the CLI the row's name.
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains("REPLY-DONE")
    })
    .await;
    let output = String::from_utf8_lossy(&collected_output(&events)).to_string();
    assert!(
        output.contains(r#""sessionTitle":"Typed In Orion""#),
        "reply carries the row name: {output}"
    );

    // Claude → orion: `/rename` persists the title beside the transcript
    // and rewrites the window title; no hook fires. Only the OSC bytes
    // come from the PTY — the sidecar is claude's file, written here.
    let sidecar_dir = transcripts.join("sess-1");
    std::fs::create_dir_all(&sidecar_dir).unwrap();
    std::fs::write(
        sidecar_dir.join("custom-title.json"),
        r#"{"customTitle":"Renamed In Claude"}"#,
    )
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: b"printf '\\033]0;\xe2\x9c\xb3 Renamed In Claude\\007'\n".to_vec(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.name == "Renamed In Claude")
        })
    })
    .await;
    assert!(
        events.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.name == "Renamed In Claude")
        }),
        "row retitled from claude's /rename: {events:#?}"
    );

    // Now the two agree: the next prompt's reply pushes nothing.
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("REPLY-T\"\"WO").into_bytes(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains("REPLY-TWO")
    })
    .await;
    let output = String::from_utf8_lossy(&collected_output(&events)).to_string();
    assert!(
        !output.contains("sessionTitle"),
        "no push once claude holds the name: {output}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A kill-and-respawn behind an attached client — Restart here, and the
/// same path a `orion worktree` relocation takes —
/// rebinds that client to the new PTY: a fresh Scrollback and the new
/// process's output arrive on the attachment it already holds, with no
/// second Attach. Before this the forward task died with the old PTY and
/// the TUI's pane sat frozen until the user clicked away and back.
#[tokio::test]
async fn restart_rebinds_an_attached_client_to_the_new_pty() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    // Stand-in CLI: announce which boot this is, then park.
    let counter = env.tmp.path().join("boots");
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nn=$(( $(cat '{c}' 2>/dev/null || echo 0) + 1 ))\necho $n > '{c}'\n\
             echo \"booted $n\"\nexec sleep 600\n",
            c = counter.display()
        ),
    )
    .unwrap();
    make_executable(&script);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let main_worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 2,
            worktree: main_worktree.id.clone(),
            name: "agent-1".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();
    let sref = SessionRef::Agent(agent_id.clone());

    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains("booted 1")
    })
    .await;

    // The daemon kills the PTY and spawns another under the same ref; the
    // attachment above is all this client ever sends.
    write_frame(
        &mut c,
        &ClientRequest::RestartAgent {
            req_id: 3,
            id: agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        find_ack(evs, 3).is_some()
            && String::from_utf8_lossy(&collected_output(evs)).contains("booted 2")
    })
    .await;
    assert!(
        matches!(find_ack(&events, 3), Some(ServerEvent::Ack { .. })),
        "restart failed: {events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::Scrollback { session, .. } if session == &sref)),
        "the rebind replays the new PTY's ring: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// Codex mirror of the claude hook test: a codex-kind agent gets its hooks
/// installed into codex's home (not the worktree — one trust approval has
/// to cover every worktree), and posts to `/api/hooks/codex` drive the same
/// status machine (PermissionRequest is codex's native waiting signal).
#[tokio::test]
async fn codex_hooks_install_and_drive_status() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let codex_home = env.tmp.path().join("codex-home");
    // A worktree copy from an older orion, alongside a foreign managed
    // group: the spawn must prune ours and leave theirs alone.
    let stale = repo.join(".codex");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(
        stale.join("hooks.json"),
        r#"{"hooks":{"Stop":[
            {"_orionManaged":true,"hooks":[{"type":"command",
              "command":"curl $ORION_API_URL/api/hooks/codex?agentId=$ORION_AGENT_ID"}]},
            {"_mcManaged":true,"hooks":[{"type":"command","command":"curl $MC_API_URL/x"}]}]}}"#,
    )
    .unwrap();
    let mut daemon =
        env.spawn_daemon_with("/bin/sh", &[("CODEX_HOME", codex_home.to_str().unwrap())]);

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    subscribe(&mut c).await;

    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted {
                    entity: Entity::Worktree(_)
                }
            )
        })
    })
    .await;
    let worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } => Some(w.clone()),
            _ => None,
        })
        .unwrap();

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "codexed".into(),
            kind: AgentKind::Codex,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    // Codex hooks were installed into codex's home — and only codex-shaped
    // ones (no claude-specific Notification/AskUserQuestion groups).
    let hooks_path = codex_home.join("hooks.json");
    assert!(hooks_path.exists(), "codex hooks installed into codex home");
    let hooks: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert!(hooks["hooks"]["Stop"][0]["_orionManaged"]
        .as_bool()
        .unwrap());
    assert!(hooks["hooks"]["Stop"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .contains("/api/hooks/codex?"));
    assert!(hooks["hooks"].get("Notification").is_none());
    assert!(hooks["hooks"].get("PreToolUse").is_none());

    // The stale worktree copy lost our group and kept the foreign one.
    let stale_hooks: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(stale.join("hooks.json")).unwrap()).unwrap();
    let stop = stale_hooks["hooks"]["Stop"].as_array().unwrap();
    assert_eq!(stop.len(), 1, "only the foreign group survives: {stop:#?}");
    assert!(stop[0]["_mcManaged"].as_bool().unwrap());

    // Drive the shell inside the agent PTY to POST codex hooks with its env.
    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let curl = |event: &str, body: &str| {
        format!(
            "curl -sS -m 3 -X POST -H \"Authorization: Bearer $ORION_API_TOKEN\" \
             -H 'Content-Type: application/json' -d '{body}' \
             \"$ORION_API_URL/api/hooks/codex?agentId=$ORION_AGENT_ID&hookEvent={event}\"\n"
        )
    };

    // UserPromptSubmit → running
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("UserPromptSubmit", r#"{"session_id":"codex-sess-1"}"#).into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: orion_core::AgentStatus::Running, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // PermissionRequest (codex's native waiting signal) → needs_feedback
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("PermissionRequest", r#"{"session_id":"codex-sess-1"}"#).into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: orion_core::AgentStatus::NeedsFeedback, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // Stop → finished
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: curl("Stop", r#"{"session_id":"codex-sess-1"}"#).into_bytes(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: orion_core::AgentStatus::Finished, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // Kind and session id survive a daemon restart (feeds `codex resume`).
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    let mut daemon2 = env.spawn_daemon();
    let mut c2 = connect(&env.sock()).await;
    handshake(&mut c2).await;
    write_frame(&mut c2, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c2, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let ServerEvent::Snapshot { agents, .. } = &events[0] else {
        panic!()
    };
    assert_eq!(agents[0].kind, AgentKind::Codex, "kind persisted");
    assert_eq!(
        agents[0].session_id.as_deref(),
        Some("codex-sess-1"),
        "codex session id persisted"
    );
    write_frame(&mut c2, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon2);
}

/// Grok mirror of the codex hook test: a grok-kind agent gets one hook
/// file of orion's own in Grok's home (`$GROK_HOME/hooks/orion.json`, read
/// with no trust prompt), and Grok's camelCase posts to `/api/hooks/grok`
/// drive the status machine and hand over the session id that
/// `grok --resume` takes after a restart.
#[tokio::test]
async fn grok_hooks_install_and_drive_status() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let grok_home = env.tmp.path().join("grok-home");
    let grok_env = [("GROK_HOME", grok_home.to_str().unwrap())];
    let mut daemon = env.spawn_daemon_with("/bin/sh", &grok_env);

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    subscribe(&mut c).await;
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted {
                    entity: Entity::Worktree(_)
                }
            )
        })
    })
    .await;
    let worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } => Some(w.clone()),
            _ => None,
        })
        .unwrap();

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "grokked".into(),
            kind: AgentKind::Grok,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    // One file in Grok's home, nothing written into the checkout.
    let hooks_path = grok_home.join("hooks").join("orion.json");
    let hooks: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert!(hooks["hooks"]["Stop"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .contains("/api/hooks/grok?"));
    assert!(hooks["hooks"].get("PermissionRequest").is_none());
    assert!(!repo.join(".grok").exists(), "no project hooks to trust");

    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let curl = |event: &str| {
        format!(
            "curl -sS -m 3 -X POST -H \"Authorization: Bearer $ORION_API_TOKEN\" \
             -H 'Content-Type: application/json' \
             -d '{{\"hookEventName\":\"{event}\",\"sessionId\":\"grok-sess-1\"}}' \
             \"$ORION_API_URL/api/hooks/grok?agentId=$ORION_AGENT_ID&hookEvent={event}\"\n"
        )
    };
    for (event, status) in [
        ("UserPromptSubmit", orion_core::AgentStatus::Running),
        ("Stop", orion_core::AgentStatus::Finished),
    ] {
        write_frame(
            &mut c,
            &ClientRequest::Input {
                session: sref.clone(),
                data: curl(event).into_bytes(),
            },
        )
        .await
        .unwrap();
        read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
            evs.iter().any(|e| {
                matches!(e, ServerEvent::StatusChanged { agent, status: s, .. }
                    if *agent == agent_id && *s == status)
            })
        })
        .await;
    }

    // The id Grok reported is the row's, for `grok --resume` on reboot.
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    let mut daemon2 = env.spawn_daemon_with("/bin/sh", &grok_env);
    let mut c2 = connect(&env.sock()).await;
    handshake(&mut c2).await;
    write_frame(&mut c2, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c2, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let ServerEvent::Snapshot { agents, .. } = &events[0] else {
        panic!()
    };
    assert_eq!(agents[0].kind, AgentKind::Grok);
    assert_eq!(agents[0].session_id.as_deref(), Some("grok-sess-1"));
    write_frame(&mut c2, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon2);
}

#[tokio::test]
async fn external_worktrees_are_adopted_and_dropped() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 1).is_some()).await;
    assert!(
        matches!(find_ack(&events, 1), Some(ServerEvent::Ack { .. })),
        "AddProject failed: {events:#?}"
    );

    // A worktree created behind orion's back — exactly what an agent (or a
    // human in another shell) does.
    let wt_path = env.tmp.path().join("repo-worktrees").join("agent-branch");
    let git_worktree = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .arg("worktree")
            .args(args)
            .arg(&wt_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(
        git_worktree(&["add", "-b", "agent-branch"]),
        "external git worktree add failed"
    );

    // The auto-sync adopts it without any client request.
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| matches!(
            e,
            ServerEvent::EntityUpserted { entity: Entity::Worktree(w) } if w.branch == "agent-branch"
        ))
    })
    .await;
    let adopted = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.branch == "agent-branch" => Some(w.clone()),
            _ => None,
        })
        .unwrap();
    assert!(!adopted.is_main, "adopted checkout is not the main row");
    assert!(
        adopted.path.exists(),
        "adopted row points at the real checkout"
    );

    // Removing it externally drops the row too (nothing lives there).
    assert!(
        git_worktree(&["remove", "--force"]),
        "external git worktree remove failed"
    );
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityRemoved { id: EntityId::Worktree(id) } if *id == adopted.id
            )
        })
    })
    .await;

    // Switching branches on the root checkout renames the main row in place
    // (the probe watches .git/HEAD, not just the worktrees registry).
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["checkout", "-b", "renamed-root"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success(),
        "git checkout -b renamed-root failed"
    );
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted { entity: Entity::Worktree(w) }
                    if w.is_main && w.branch == "renamed-root"
            )
        })
    })
    .await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            ServerEvent::EntityUpserted { entity: Entity::Worktree(w) }
                if w.is_main && w.branch == "renamed-root"
        )),
        "main row should refresh to the new branch: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `orion upgrade` daemon handoff: with a live session the old daemon is
/// left running (restart is the user's call); once idle, the upgrade shuts
/// it down so the next launch spawns the new binary.
#[tokio::test]
async fn upgrade_shuts_down_idle_daemon_but_spares_live_sessions() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.clone(),
            name: None,
            create_missing: false,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        find_ack(evs, 1).is_some()
            && evs.iter().any(|e| {
                matches!(
                    e,
                    ServerEvent::EntityUpserted {
                        entity: Entity::Worktree(_)
                    }
                )
            })
    })
    .await;
    let main_worktree = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.is_main => Some(w.clone()),
            _ => None,
        })
        .expect("main worktree upsert");

    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            req_id: 2,
            worktree: main_worktree.id.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let term_id = term_id.clone();

    // Stub installer: the upgrade command runs it, then handles the daemon.
    let script = env.tmp.path().join("stub-install.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    let run_upgrade = || {
        env.cli()
            .args(["upgrade", "--force"])
            .env(env::INSTALL_URL, format!("file://{}", script.display()))
            .output()
            .unwrap()
    };

    // A live terminal PTY keeps the daemon alive through the upgrade.
    let out = run_upgrade();
    assert!(
        out.status.success(),
        "upgrade failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("1 live session"),
        "expected live-session note, got: {stdout}"
    );
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "daemon must keep running while sessions are live"
    );

    // Exit the shell; the daemon marks the terminal dead and is now idle.
    let sref = SessionRef::Terminal(term_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref,
            data: b"exit\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::EntityUpserted { entity: Entity::Terminal(t) }
                    if t.id == term_id && !t.alive
            )
        })
    })
    .await;

    let out = run_upgrade();
    assert!(
        out.status.success(),
        "idle upgrade failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("no live sessions"),
        "expected idle-shutdown note, got: {stdout}"
    );
    wait_for_exit(&mut daemon);
}

/// AddProject with `create_missing` makes the directory and `git init`s it.
/// An existing folder outside any repository is refused as it stands (not a
/// git repository) and `git init`ed with `create_missing` — the client's
/// confirm.
#[tokio::test]
async fn add_project_creates_missing_dir_and_inits() {
    let env = TestEnv::new();
    let mut daemon = env.spawn_daemon();

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;

    let new_dir = env.tmp.path().join("brand-new-project");
    assert!(!new_dir.exists());
    write_frame(
        &mut c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: new_dir.clone(),
            name: None,
            create_missing: true,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 1).is_some()).await;
    assert!(
        matches!(
            find_ack(&events, 1),
            Some(ServerEvent::Ack {
                created: Some(EntityId::Project(_)),
                ..
            })
        ),
        "AddProject with create_missing failed: {events:#?}"
    );
    assert!(new_dir.join(".git").is_dir(), "git init ran in the new dir");

    // An existing folder in no repository: refused as it stands…
    let plain_dir = env.tmp.path().join("plain-folder");
    std::fs::create_dir_all(&plain_dir).unwrap();
    for (req_id, create_missing) in [(2, false), (3, true)] {
        write_frame(
            &mut c,
            &ClientRequest::AddProject {
                req_id,
                path: plain_dir.clone(),
                name: None,
                create_missing,
            },
        )
        .await
        .unwrap();
        let events =
            read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, req_id).is_some()).await;
        if create_missing {
            // …and `git init`ed once the user said yes.
            assert!(
                matches!(
                    find_ack(&events, req_id),
                    Some(ServerEvent::Ack {
                        created: Some(EntityId::Project(_)),
                        ..
                    })
                ),
                "AddProject with create_missing on a plain folder failed: {events:#?}"
            );
            assert!(
                plain_dir.join(".git").is_dir(),
                "git init ran in the folder"
            );
        } else {
            assert!(
                matches!(find_ack(&events, req_id), Some(ServerEvent::Error { .. })),
                "expected not-a-git-repo error: {events:#?}"
            );
            assert!(!plain_dir.join(".git").exists(), "nothing inited unasked");
        }
    }

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// Subscribe + AddProject boilerplate; returns the main worktree row.
async fn add_project_get_main_worktree(c: &mut UnixStream, repo: &Path) -> orion_core::Worktree {
    write_frame(c, &ClientRequest::Subscribe).await.unwrap();
    read_events_until(c, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    write_frame(
        c,
        &ClientRequest::AddProject {
            req_id: 1,
            path: repo.to_path_buf(),
            name: None,
            create_missing: false,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(c, EVENT_TIMEOUT, |evs| {
        find_ack(evs, 1).is_some()
            && evs.iter().any(|e| {
                matches!(
                    e,
                    ServerEvent::EntityUpserted {
                        entity: Entity::Worktree(w)
                    } if w.is_main
                )
            })
    })
    .await;
    events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.is_main => Some(w.clone()),
            _ => None,
        })
        .expect("main worktree upsert")
}

/// The SPARE WORKTREES under `repo`'s WORKTREE DIR, by directory name.
fn spare_dirs(repo: &Path) -> Vec<String> {
    let dir = repo.parent().unwrap().join(".orion-worktrees").join("repo");
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| orion_core::is_spare_branch(name))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

async fn until(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "{what} never happened"
        );
        tokio::time::sleep(POLL_STEP).await;
    }
}

/// A new-worktree launch on the `⌘N` account takes the project's SPARE
/// WORKTREE end to end: the daemon cuts it for the project in use and
/// boots the CLI in it; the launch's `CreateWorktree` comes back as that
/// checkout under the launch's branch; its `CreateAgent` adopts the CLI
/// that was already booted and types the task into it; and a new spare is
/// cut behind it.
#[tokio::test]
async fn a_new_worktree_launch_takes_the_spare_and_types_its_task() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    env.write_config(r#"{"claude_enabled": true}"#);
    // Stand-in claude: says it booted (SessionStart, as claude's hook
    // does), leaves a mark, then sits at a shell prompt.
    let script = env.tmp.path().join("spare-agent.sh");
    std::fs::write(
        &script,
        concat!(
            "#!/bin/sh\n",
            "curl -sS -m 3 -X POST -H \"Authorization: Bearer $ORION_API_TOKEN\" \\\n",
            "  -H 'Content-Type: application/json' -d '{\"session_id\":\"spare-sid\"}' \\\n",
            "  \"$ORION_API_URL/api/hooks/claude?agentId=$ORION_AGENT_ID&hookEvent=SessionStart\" \\\n",
            "  >/dev/null 2>&1\n",
            "touch .spare-booted\n",
            "echo SPARE_BOOTED\n",
            "exec /bin/sh\n",
        ),
    )
    .unwrap();
    make_executable(&script);
    let mut daemon =
        env.spawn_daemon_with(script.to_str().unwrap(), &[(env::SPARE_TICK_MS, "200")]);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let main = add_project_get_main_worktree(&mut c, &repo).await;

    // Adding the project is using it: its spare is cut and its CLI boots.
    let worktrees = repo.parent().unwrap().join(".orion-worktrees").join("repo");
    until("the spare's CLI booting", SPAWN_CHAIN_TIMEOUT, || {
        spare_dirs(&repo)
            .first()
            .is_some_and(|name| worktrees.join(name).join(".spare-booted").exists())
    })
    .await;
    // Its CLI is up a beat before the daemon files the spare away.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let spare = spare_dirs(&repo).remove(0);

    let claude = orion_core::harness::builtin("claude").unwrap();
    write_frame(
        &mut c,
        &ClientRequest::CreateWorktree {
            req_id: 3,
            project: main.project_id.clone(),
            branch: "feat-spare".into(),
            base: None,
            existing: false,
            launch: Some(orion_core::LaunchSpec {
                kind: AgentKind::Claude,
                custom_harness: None,
                model: claude.default_model().map(String::from),
                effort: claude.default_effort().map(String::from),
                mode: Default::default(),
            }),
        },
    )
    .await
    .unwrap();
    let row_of = |evs: &[ServerEvent]| {
        evs.iter().find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if !w.is_main => Some(w.clone()),
            _ => None,
        })
    };
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        matches!(find_ack(evs, 3), Some(ServerEvent::Error { .. }))
            || (find_ack(evs, 3).is_some() && row_of(evs).is_some())
    })
    .await;
    let Some(ServerEvent::Ack {
        created: Some(EntityId::Worktree(worktree)),
        ..
    }) = find_ack(&events, 3)
    else {
        panic!("CreateWorktree failed: {events:#?}");
    };
    let row = row_of(&events).unwrap();
    assert_eq!(&row.id, worktree);
    assert_eq!(row.branch, "feat-spare");
    assert_eq!(
        row.path.file_name().unwrap().to_string_lossy(),
        spare,
        "the spare's own checkout, its directory keeping its name"
    );

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 4,
            worktree: worktree.clone(),
            name: String::new(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: claude.default_model().map(String::from),
            effort: claude.default_effort().map(String::from),
            auto_title: true,
            starting_prompt: Some("echo SPARE_TOOK_THE_TASK".into()),
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 4).is_some()).await;
    let Some(ServerEvent::Ack {
        created: Some(EntityId::Agent(agent)),
        ..
    }) = find_ack(&events, 4)
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: SessionRef::Agent(agent.clone()),
            from_seq: None,
            cols: 100,
            rows: 30,
        },
    )
    .await
    .unwrap();
    // Booted before the launch (its mark is in the replay), and handed the
    // task: the typed line, then what it printed.
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        let out = String::from_utf8_lossy(&collected_output(evs)).into_owned();
        out.contains("SPARE_BOOTED") && out.matches("SPARE_TOOK_THE_TASK").count() >= 2
    })
    .await;

    until("a new spare behind it", SPAWN_CHAIN_TIMEOUT, || {
        spare_dirs(&repo).iter().any(|name| *name != spare)
    })
    .await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `kill -0` liveness probe (also true for an unreaped zombie).
/// An agent CLI that isn't installed must be refused up front. Before this
/// check the create "succeeded": the login shell printed `command not found`
/// into a PTY that died at once, leaving a dead session row indistinguishable
/// from a fresh one.
#[tokio::test]
async fn create_agent_refuses_when_the_cli_is_not_installed() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let shell = env.blind_shell();
    let mut daemon = env.spawn_daemon_with_shell(&shell);

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    for (req_id, kind, want) in [
        (10u64, AgentKind::Claude, "claude"),
        (11, AgentKind::Codex, "codex"),
        // Cursor's binary is `cursor-agent`; the message must name that, not
        // the kind, or the user goes looking for the wrong thing to install.
        (12, AgentKind::Cursor, "cursor-agent"),
        (13, AgentKind::OpenCode, "opencode"),
    ] {
        write_frame(
            &mut c,
            &ClientRequest::CreateAgent {
                mode: Default::default(),
                req_id,
                worktree: worktree.id.clone(),
                name: format!("agent-{req_id}"),
                kind,
                custom_harness: None,
                model: None,
                effort: None,
                auto_title: false,
                starting_prompt: None,
                automation: None,
            },
        )
        .await
        .unwrap();
        let events = read_events_until(&mut c, SPAWN_CHAIN_TIMEOUT, |evs| {
            evs.iter().any(|e| {
                matches!(e, ServerEvent::Error { req_id: Some(r), .. } if *r == req_id)
                    || matches!(e, ServerEvent::Ack { req_id: r, .. } if *r == req_id)
            })
        })
        .await;
        let message = events
            .iter()
            .find_map(|e| match e {
                ServerEvent::Error {
                    req_id: Some(r),
                    message,
                } if *r == req_id => Some(message.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{kind:?} create must be refused, got: {events:#?}"));
        assert!(
            message.starts_with(&format!("{want} was not found on your PATH")),
            "{kind:?}: {message}"
        );
    }

    // And no half-created rows left behind in the Sessions column.
    let events = subscribe(&mut c).await;
    let agents = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::Snapshot { agents, .. } => Some(agents.clone()),
            _ => None,
        })
        .expect("snapshot");
    assert!(agents.is_empty(), "refused creates left rows: {agents:#?}");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// The mirror of the refusal: when the CLI *is* on the login shell's PATH the
/// check must stay out of the way — guards against the probe being so strict
/// (or so slow) that it blocks legitimate creates.
#[tokio::test]
async fn create_agent_succeeds_when_the_cli_is_on_the_login_shell_path() {
    let env = TestEnv::new();
    let repo = env.make_repo();

    // A stub `claude` that just sits there, reachable only via this shell.
    let bin = env.tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("claude");
    std::fs::write(&stub, "#!/bin/sh\nsleep 60\n").unwrap();
    make_executable(&stub);

    let shell = env.tmp.path().join("seeing-shell.sh");
    std::fs::write(
        &shell,
        format!(
            "#!/bin/sh\nPATH={}:/usr/bin:/bin\nexport PATH\nexec /bin/sh -c \"$4\"\n",
            bin.display()
        ),
    )
    .unwrap();
    make_executable(&shell);

    let mut daemon = env.spawn_daemon_with_shell(&shell);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 7,
            worktree: worktree.id.clone(),
            name: "real-agent".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, SPAWN_CHAIN_TIMEOUT, |evs| {
        find_ack(evs, 7).is_some()
            || evs.iter().any(|e| {
                matches!(
                    e,
                    ServerEvent::Error {
                        req_id: Some(7),
                        ..
                    }
                )
            })
    })
    .await;
    assert!(
        matches!(
            find_ack(&events, 7),
            Some(ServerEvent::Ack {
                created: Some(EntityId::Agent(_)),
                ..
            })
        ),
        "an installed CLI must still create: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A TUI built off other protocol types than the daemon it reaches — a
/// fresh install talking to a daemon still running the old build, with
/// PROTOCOL_VERSION left where it was — sends a request the daemon can't
/// decode. The daemon refuses that one request by its req_id, so the
/// launch waiting on it fails visibly, and goes on serving. It used to end
/// the connection: the TUI sat connected to nothing, and every launch
/// typed into it went nowhere, its prompt with it.
#[tokio::test]
async fn an_undecodable_request_is_refused_and_the_connection_kept() {
    let env = TestEnv::new();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;

    // `{variant: [fields…]}` is how a request travels; this one names a
    // real variant with fields no build of it has.
    let skewed = std::collections::HashMap::from([("CreateAgent", (9u64, "plan"))]);
    write_frame(&mut c, &skewed).await.unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| matches!(e, ServerEvent::Error { .. }))
    })
    .await;
    match events.last() {
        Some(ServerEvent::Error { req_id, message }) => {
            assert_eq!(*req_id, Some(9), "the refusal names the request");
            assert_eq!(message, orion_core::UNDECODABLE_FRAME_HINT);
        }
        other => panic!("expected an Error, got {other:?}"),
    }

    subscribe(&mut c).await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

async fn wait_pid_dead(pid: i32, timeout: Duration, what: &str) {
    let deadline = tokio::time::Instant::now() + timeout;
    while pid_alive(pid) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{what} (pid {pid}) still running after {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn create_agent_get_id(
    c: &mut UnixStream,
    worktree: &orion_core::WorktreeId,
    name: &str,
    req_id: u64,
) -> orion_core::AgentId {
    write_frame(
        c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id,
            worktree: worktree.clone(),
            name: name.into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(c, EVENT_TIMEOUT, |evs| find_ack(evs, req_id).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(id)),
        ..
    } = find_ack(&events, req_id).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    id.clone()
}

/// Poll a pidfile the fake agent writes on boot.
async fn read_pidfile(path: &Path) -> i32 {
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        if let Ok(s) = std::fs::read_to_string(path) {
            if let Ok(pid) = s.trim().parse() {
                return pid;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "pidfile {path:?} never appeared"
        );
        tokio::time::sleep(POLL_STEP).await;
    }
}

/// Archiving or deleting an agent must kill its CLI process — sessions must
/// not keep burning memory/CPU once the user has put them away.
#[tokio::test]
async fn archive_and_delete_kill_the_agent_process() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let pid_dir = env.tmp.path().join("pids");
    std::fs::create_dir_all(&pid_dir).unwrap();
    // Stand-in CLI: record the pid, then exec into a long sleep (same pid).
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > '{}'/$ORION_AGENT_ID.pid\nexec sleep 600\n",
            pid_dir.display()
        ),
    )
    .unwrap();
    make_executable(&script);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    let a1 = create_agent_get_id(&mut c, &worktree.id, "to-archive", 2).await;
    let a2 = create_agent_get_id(&mut c, &worktree.id, "to-delete", 3).await;
    let pid1 = read_pidfile(&pid_dir.join(format!("{}.pid", a1.0))).await;
    let pid2 = read_pidfile(&pid_dir.join(format!("{}.pid", a2.0))).await;
    assert!(pid_alive(pid1) && pid_alive(pid2), "fake CLIs should be up");

    // ---- archive kills the CLI and broadcasts archived + not-alive ----
    write_frame(
        &mut c,
        &ClientRequest::ArchiveAgent {
            req_id: 4,
            id: a1.clone(),
        },
    )
    .await
    .unwrap();
    // The Ack and the EntityUpserted broadcast race on the client stream —
    // wait for both.
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        find_ack(evs, 4).is_some()
            && evs.iter().any(|e| {
                matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                    if a.id == a1 && a.archived)
            })
    })
    .await;
    let archived = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Agent(a),
            } if a.id == a1 && a.archived => Some(a.clone()),
            _ => None,
        })
        .expect("archive upsert");
    assert!(
        !archived.alive,
        "archived agent should not be alive: {archived:?}"
    );
    wait_pid_dead(pid1, EVENT_TIMEOUT, "archived agent CLI").await;
    assert!(pid_alive(pid2), "the other agent must be untouched");

    // ---- delete kills the CLI too ----
    write_frame(
        &mut c,
        &ClientRequest::DeleteAgent {
            req_id: 5,
            id: a2.clone(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        find_ack(evs, 5).is_some()
            && evs
                .iter()
                .any(|e| matches!(e, ServerEvent::EntityRemoved { id: EntityId::Agent(id) } if *id == a2))
    })
    .await;
    wait_pid_dead(pid2, EVENT_TIMEOUT, "deleted agent CLI").await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A wedged CLI that ignores SIGHUP still gets cleared on archive: the kill
/// watchdog SIGKILLs its whole process group (grandchildren included) after
/// the grace period.
#[tokio::test]
async fn archive_sigkills_an_agent_that_ignores_sighup() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let dir = env.tmp.path().to_path_buf();
    // HUP-immune stand-in with a background child; `trap '' HUP` is inherited
    // by `sleep`, so neither dies from the polite signal alone.
    let script = dir.join("stubborn-agent.sh");
    std::fs::write(
        &script,
        format!(
            concat!(
                "#!/bin/sh\n",
                "trap '' HUP\n",
                "echo $$ > '{d}/agent.pid'\n",
                "sleep 600 &\n",
                "echo $! > '{d}/child.pid'\n",
                "wait\n",
            ),
            d = dir.display()
        ),
    )
    .unwrap();
    make_executable(&script);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "stubborn".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();
    let shell_pid = read_pidfile(&dir.join("agent.pid")).await;
    let child_pid = read_pidfile(&dir.join("child.pid")).await;

    write_frame(
        &mut c,
        &ClientRequest::ArchiveAgent {
            req_id: 3,
            id: agent_id,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 3).is_some()).await;
    // SIGHUP alone can't clear these; the ~3s watchdog escalation must.
    wait_pid_dead(shell_pid, SLOW_TIMEOUT, "HUP-immune agent CLI").await;
    wait_pid_dead(child_pid, SLOW_TIMEOUT, "agent CLI's grandchild").await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// The launch resolves the CLI through the login shell the way a typed
/// command would, so a `claude` the rc files reroute — an alias, a function
/// — is what runs, not the binary on PATH behind it. That shell then keeps
/// the agent as a job in a process group of its own, so archiving has to
/// reach past the shell: the polite SIGHUP takes the shell alone (a
/// non-interactive one forwards nothing) and reparents the job to init, and
/// only a sweep taken before the signal still knows which group to hang up
/// — and, for one that shrugs that off too, to SIGKILL.
#[tokio::test]
async fn create_agent_runs_the_shells_own_claude_and_archive_clears_its_job() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let dir = env.tmp.path().to_path_buf();
    // The rc file: job control on, and a `claude` function that records its
    // argv and parks an HUP-immune job in a group of its own.
    let rc = dir.join("rc.sh");
    std::fs::write(
        &rc,
        format!(
            concat!(
                "set -m\n",
                "claude() {{\n",
                "  echo \"routed $*\" > '{d}/routed'\n",
                "  sh -c 'trap \"\" HUP; echo $$ > \"{d}/job.pid\"; sleep 600' &\n",
                "  wait\n",
                "}}\n",
            ),
            d = dir.display()
        ),
    )
    .unwrap();
    // A `$SHELL` that sources it ahead of the `-c` string, as `-l -i` would
    // source ~/.zshrc.
    let shell = dir.join("routing-shell.sh");
    std::fs::write(
        &shell,
        format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\nexport PATH\nexec /bin/bash -c \". '{}'; $4\"\n",
            rc.display()
        ),
    )
    .unwrap();
    make_executable(&shell);
    let mut daemon = env.spawn_daemon_with_shell(&shell);

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "routed", 2).await;

    // The function ran, with the CLI's argv, in place of any binary.
    let job_pid = read_pidfile(&dir.join("job.pid")).await;
    let routed = std::fs::read_to_string(dir.join("routed")).unwrap();
    assert!(
        routed.starts_with("routed --append-system-prompt "),
        "{routed:?}"
    );
    assert!(pid_alive(job_pid), "the agent's job should be up");

    write_frame(
        &mut c,
        &ClientRequest::ArchiveAgent {
            req_id: 3,
            id: agent_id,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 3).is_some()).await;
    // SIGHUP ends the shell and orphans the job; the watchdog's sweep must
    // still clear it once the grace period is up.
    wait_pid_dead(job_pid, SLOW_TIMEOUT, "agent job the shell left behind").await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// One PrewarmWorktreeSessions boots the worktree's most recently active
/// agent — no Attach involved — so the session the selection most likely
/// opens next replays a booted screen. Nothing else is warmed: a plain
/// terminal waits for its own attach, and archived agents stay dead.
#[tokio::test]
async fn prewarm_worktree_sessions_boots_the_most_recent_agent() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    // One agent, one terminal, one archived agent — every PTY dies with the
    // daemon below.
    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "warmed".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            req_id: 3,
            worktree: worktree.id.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 3).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 3).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let term_id = term_id.clone();

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 4,
            worktree: worktree.id.clone(),
            name: "shelved".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 4).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(archived_id)),
        ..
    } = find_ack(&events, 4).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let archived_id = archived_id.clone();
    write_frame(
        &mut c,
        &ClientRequest::ArchiveAgent {
            req_id: 5,
            id: archived_id.clone(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 5).is_some()).await;

    // Restart: rows persist, every PTY is dead.
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
    let mut daemon2 = env.spawn_daemon();
    let mut c2 = connect(&env.sock()).await;
    handshake(&mut c2).await;
    write_frame(&mut c2, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c2, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let ServerEvent::Snapshot {
        agents, terminals, ..
    } = &events[0]
    else {
        panic!("expected snapshot");
    };
    assert!(agents.iter().all(|a| !a.alive), "agents dead after restart");
    assert!(
        terminals.iter().all(|t| !t.alive),
        "terminals dead after restart"
    );

    // One prewarm revives the agent (its upsert flips alive)…
    write_frame(
        &mut c2,
        &ClientRequest::PrewarmWorktreeSessions {
            worktree: worktree.id.clone(),
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c2, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.alive)
        })
    })
    .await;
    // …leaves the terminal for its own attach…
    assert!(
        !events.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Terminal(t) }
                if t.id == term_id && t.alive)
        }),
        "terminal not warmed: {events:#?}"
    );
    // …and never touches the archived agent.
    assert!(
        !events.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == archived_id && a.alive)
        }),
        "archived agent stayed dead: {events:#?}"
    );

    write_frame(&mut c2, &ClientRequest::Shutdown)
        .await
        .unwrap();
    wait_for_exit(&mut daemon2);
}

/// The idle reaper kills sessions in worktrees no client is looking at once
/// they age past the idle timeout — but spares terminals with a
/// command still running, and never touches an attached session no matter
/// how long it idles. A reaped agent revives on the next attach.
#[tokio::test]
async fn idle_sessions_reap_unwatched_but_spare_busy_and_attached() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon_with(
        "/bin/sh",
        &[(env::IDLE_REAP_MS, "200"), (env::IDLE_TIMEOUT_MS, "2000")],
    );
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "idler".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    write_frame(
        &mut c,
        &ClientRequest::CreateTerminal {
            req_id: 3,
            worktree: worktree.id.clone(),
            name: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 3).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Terminal(term_id)),
        ..
    } = find_ack(&events, 3).unwrap()
    else {
        panic!("CreateTerminal failed: {events:#?}");
    };
    let term_id = term_id.clone();

    // Give the terminal a running command, then stop looking at anything.
    let term_sref = SessionRef::Terminal(term_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: term_sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: term_sref.clone(),
            data: b"sleep 30\n".to_vec(),
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Detach {
            session: term_sref.clone(),
        },
    )
    .await
    .unwrap();

    // Unwatched: the idle agent is reaped after ~2s…
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && !a.alive)
        })
    })
    .await;
    // …while the terminal's sleep keeps it alive.
    let term_reaped = |evs: &[ServerEvent]| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Terminal(t) }
                if t.id == term_id && !t.alive)
        })
    };
    assert!(!term_reaped(&events), "busy terminal spared: {events:#?}");

    // Attaching revives the agent; an attached session then idles forever.
    let agent_sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: agent_sref.clone(),
            from_seq: None,
            cols: 80,
            rows: 24,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.alive)
        })
    })
    .await;
    // Well past the 2s timeout with sweeps every 200ms.
    tokio::time::sleep(Duration::from_secs(4)).await;
    write_frame(
        &mut c,
        &ClientRequest::RenameAgent {
            req_id: 6,
            id: agent_id.clone(),
            name: "still-here".into(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 6).is_some()).await;
    assert!(
        !events.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && !a.alive)
        }),
        "attached agent never reaped: {events:#?}"
    );
    assert!(
        !term_reaped(&events),
        "in-view terminal spared: {events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A finished agent whose backgrounded tool call is still running — a job
/// it detached from its terminal, the way Claude Code runs a
/// `run_in_background` Bash call or a Monitor watch — is spared by the idle
/// reaper until that job ends, and then gets the full timeout over again.
/// A child the agent keeps inside its own terminal session (an MCP server)
/// does not count: that agent is reaped on schedule (#78).
#[tokio::test]
async fn idle_agent_with_a_detached_job_is_spared_until_it_ends() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon_with(
        "/bin/sh",
        &[(env::IDLE_REAP_MS, "200"), (env::IDLE_TIMEOUT_MS, "2000")],
    );
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let worker = create_agent_get_id(&mut c, &worktree.id, "worker", 2).await;
    let resident = create_agent_get_id(&mut c, &worktree.id, "resident", 3).await;

    // Each stand-in agent (`/bin/sh`) gets a child, then nobody looks at
    // either. The worker's is a job in a session of its own, as Claude
    // spawns a backgrounded Bash call; the resident's is an ordinary child
    // inside its session, the shape of an MCP server.
    let started = tokio::time::Instant::now();
    for (id, line) in [
        (
            &worker,
            "python3 -c 'import subprocess; subprocess.run([\"sleep\", \"5\"], start_new_session=True)'\n",
        ),
        (&resident, "sleep 30\n"),
    ] {
        let session = SessionRef::Agent(id.clone());
        write_frame(
            &mut c,
            &ClientRequest::Attach {
                session: session.clone(),
                from_seq: None,
                cols: 80,
                rows: 24,
            },
        )
        .await
        .unwrap();
        write_frame(
            &mut c,
            &ClientRequest::Input {
                session: session.clone(),
                data: line.as_bytes().to_vec(),
            },
        )
        .await
        .unwrap();
        write_frame(&mut c, &ClientRequest::Detach { session })
            .await
            .unwrap();
    }
    let reaped = |evs: &[ServerEvent], id: &orion_core::AgentId| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if &a.id == id && !a.alive)
        })
    };

    // The resident goes after ~2s; the worker's job keeps it alive.
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| reaped(evs, &resident)).await;
    assert!(
        !reaped(&events, &worker),
        "worker spared while its job runs: {events:#?}"
    );

    // The job ends at ~5s, and the worker goes a full timeout after that —
    // not on the next sweep: the clock restarted when the job ended.
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| reaped(evs, &worker)).await;
    assert!(
        started.elapsed() >= Duration::from_millis(6500),
        "reaped {:?} after the job started; the timeout restarts when it ends",
        started.elapsed()
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// An idle agent with text typed into its input box and not sent is spared
/// by the idle reaper: the draft lives only in the CLI's memory, so killing
/// it would lose notes parked there to pick up later. An empty box — its
/// placeholder drawn dim — is reaped on schedule, and so is the parked
/// agent once its box no longer holds text.
#[tokio::test]
async fn idle_agent_with_an_unsent_draft_is_spared() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon_with(
        "/bin/sh",
        &[(env::IDLE_REAP_MS, "200"), (env::IDLE_TIMEOUT_MS, "2000")],
    );
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let parked = create_agent_get_id(&mut c, &worktree.id, "parked", 2).await;
    let blank = create_agent_get_id(&mut c, &worktree.id, "blank", 3).await;

    // Each stand-in agent (`/bin/sh`) draws Claude Code's input box: the
    // prompt between two rules. The parked one's holds typed notes; the
    // blank one's only the dim placeholder. Octal escapes, so the shell's
    // echo of the command carries no box of its own.
    let rule = r"\342\224\200".repeat(40);
    let draw = |inside: &str| format!("printf '{rule}\\n\\342\\235\\257 {inside}\\n{rule}\\n'\n");
    for (id, line) in [
        (&parked, draw("notes for later")),
        (&blank, draw(r"\033[2mTry refactor\033[22m")),
    ] {
        let session = SessionRef::Agent(id.clone());
        write_frame(
            &mut c,
            &ClientRequest::Attach {
                session: session.clone(),
                from_seq: None,
                cols: 80,
                rows: 24,
            },
        )
        .await
        .unwrap();
        write_frame(
            &mut c,
            &ClientRequest::Input {
                session: session.clone(),
                data: line.into_bytes(),
            },
        )
        .await
        .unwrap();
        write_frame(&mut c, &ClientRequest::Detach { session })
            .await
            .unwrap();
    }
    let reaped = |evs: &[ServerEvent], id: &orion_core::AgentId| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if &a.id == id && !a.alive)
        })
    };

    // The blank box goes after ~2s…
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| reaped(evs, &blank)).await;
    assert!(!reaped(&events, &parked), "draft spared: {events:#?}");
    // …and the draft keeps the parked agent alive well past the timeout.
    tokio::time::sleep(Duration::from_secs(4)).await;
    write_frame(
        &mut c,
        &ClientRequest::RenameAgent {
            req_id: 4,
            id: parked.clone(),
            name: "still-parked".into(),
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 4).is_some()).await;
    assert!(!reaped(&events, &parked), "draft still spared: {events:#?}");

    // The box cleared (the screen wiped), the parked agent is reaped too.
    let session = SessionRef::Agent(parked.clone());
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session,
            data: b"printf '\\033[H\\033[2J'\n".to_vec(),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| reaped(evs, &parked)).await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

fn wait_for_exit(daemon: &mut DaemonProc) {
    let deadline = std::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        match daemon.try_wait().unwrap() {
            Some(status) => {
                assert!(status.success(), "daemon exited with {status:?}");
                return;
            }
            None if std::time::Instant::now() < deadline => std::thread::sleep(POLL_STEP),
            None => {
                let _ = daemon.kill();
                panic!("daemon did not exit after Shutdown");
            }
        }
    }
}

/// Poll the env dump the fake agent CLI writes on boot, returning the
/// ORION_* variables the real CLI's hooks (and `orion rename`) would see.
async fn read_env_file(path: &Path) -> std::collections::HashMap<String, String> {
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        if let Ok(s) = std::fs::read_to_string(path) {
            let map: std::collections::HashMap<String, String> = s
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            if map.contains_key(env::API_URL) && map.contains_key(env::API_TOKEN) {
                return map;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "agent env dump {path:?} never appeared"
        );
        tokio::time::sleep(POLL_STEP).await;
    }
}

/// Raw HTTP POST to the daemon's hook receiver, standing in for the curl
/// one-liner the installed hook runs; returns (status, body) — the body is
/// what the hook would pipe into the CLI's stdout.
async fn hook_post(port: u16, path_query: &str, token: &str) -> (u16, String) {
    hook_post_json(port, path_query, token, r#"{"session_id":"s1"}"#).await
}

/// `hook_post` with the payload the CLI would have piped in.
async fn hook_post_json(port: u16, path_query: &str, token: &str, payload: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let req = format!(
        "POST {path_query} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).to_string();
    let status: u16 = text.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

/// The whole auto-title loop over real processes: a default-named agent's
/// UserPromptSubmit hook response carries the titling instruction, the
/// `orion rename` CLI (what the model runs) applies it exactly once and
/// broadcasts the new name, and afterwards the instruction stops and a
/// retitle attempt is declined without failing.
#[tokio::test]
async fn auto_title_instruction_and_rename_flow() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let env_dir = env.tmp.path().join("agent-env");
    std::fs::create_dir_all(&env_dir).unwrap();
    // Stand-in CLI: capture the ORION_* env its hooks would use, then park.
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nenv | grep '^ORION_' > '{}'/$ORION_AGENT_ID.env\nexec sleep 600\n",
            env_dir.display()
        ),
    )
    .unwrap();
    make_executable(&script);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;

    // Created with the accepted default name → auto-title pending.
    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 2,
            worktree: worktree.id.clone(),
            name: "agent-1".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: true,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();

    let agent_env = read_env_file(&env_dir.join(format!("{}.env", agent_id.0))).await;
    let port: u16 = agent_env[env::API_URL]
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let token = agent_env[env::API_TOKEN].clone();
    let submit_path = format!(
        "/api/hooks/claude?agentId={}&hookEvent=UserPromptSubmit",
        agent_id.0
    );

    // First prompt on the untitled session: instruction rides the response.
    let (status, body) = hook_post(port, &submit_path, &token).await;
    assert_eq!(status, 200);
    assert_eq!(body, orion_daemon::hooks::auto_title_injection());

    // The model obeys — `orion rename` runs with the session's env.
    let out = agent_cli(&env, &agent_id, &["rename", "Fix", "Login", "Redirect"]);
    assert!(out.status.success(), "rename failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Fix Login Redirect"), "stdout: {stdout}");
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.name == "Fix Login Redirect")
        })
    })
    .await;

    // Titled now: the next prompt injects no instruction — instead the
    // reply hands Claude the row's name as its own session title (CLAUDE
    // TITLE SYNC), so `/resume` and `/rc` show what the row shows.
    let (status, body) = hook_post(port, &submit_path, &token).await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        orion_daemon::hooks::user_prompt_reply(false, Some("Fix Login Redirect"))
    );
    assert!(
        !body.contains("additionalContext"),
        "no instruction: {body}"
    );

    // A repeat attempt is declined as a settled answer (exit 0), not a fault.
    let out = agent_cli(&env, &agent_id, &["rename", "Another", "Title"]);
    assert!(out.status.success(), "declined rename must exit 0: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("already has a title"), "stdout: {stdout}");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `orion open <file>…` from inside a session, end to end over real
/// processes: the CLI (what the model runs) resolves the paths against its
/// own cwd, the daemon checks the caller and fans the files out to every
/// subscriber as one `FilesOpened` carrying the agent's checkout — and a
/// path that does not exist, or is not a text file, fails in the CLI
/// before anything is sent.
#[tokio::test]
async fn orion_open_cli_hands_the_files_to_every_subscriber() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(&script, "#!/bin/sh\nexec sleep 600\n").unwrap();
    make_executable(&script);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "agent-1", 2).await;

    let notes = repo.join("docs").join("notes.md");
    std::fs::create_dir_all(notes.parent().unwrap()).unwrap();
    std::fs::write(&notes, "# notes\n").unwrap();
    let main_rs = repo.join("main.rs");
    std::fs::write(&main_rs, "fn main() {}\n").unwrap();

    // Relative paths resolve against the CLI's cwd — the agent's — and a
    // `:42` is the line that tab opens on.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_orion"))
        .args(["open", "docs/notes.md", "main.rs:42"])
        .current_dir(&repo)
        .env(env::RUNTIME_DIR, &env.runtime_dir)
        .env(env::AGENT_ID, &agent_id.0)
        .output()
        .unwrap();
    assert!(out.status.success(), "open failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("opened 2 files"), "stdout: {stdout}");

    let want: Vec<PathBuf> = [&notes, &main_rs]
        .iter()
        .map(|p| std::fs::canonicalize(p).unwrap())
        .collect();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::FilesOpened { .. }))
    })
    .await;
    let opened = events
        .iter()
        .find(|e| matches!(e, ServerEvent::FilesOpened { .. }))
        .unwrap();
    let ServerEvent::FilesOpened {
        agent,
        root,
        paths,
        lines,
    } = opened
    else {
        unreachable!()
    };
    assert_eq!(agent, &agent_id);
    assert_eq!(root, &worktree.path, "the agent's checkout rides along");
    assert_eq!(paths, &want, "absolute, in the order given");
    assert_eq!(lines, &[None, Some(42)], "each file's line, by place");

    // A missing file is the CLI's error, before the daemon hears anything.
    let out = agent_cli(&env, &agent_id, &["open", "/nowhere/at/all.md"]);
    assert!(!out.status.success(), "a missing file must fail: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no such file"), "stderr: {stderr}");

    // So is a binary file: a terminal has nothing to show for a PNG, and
    // the model is told to name the path instead.
    let png = repo.join("shot.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap();
    let out = agent_cli(&env, &agent_id, &["open", png.to_str().unwrap()]);
    assert!(!out.status.success(), "a binary file must fail: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not a text file"), "stderr: {stderr}");

    // Outside a session there is no row to open for.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_orion"))
        .args(["open", main_rs.to_str().unwrap()])
        .env(env::RUNTIME_DIR, &env.runtime_dir)
        .env_remove(env::AGENT_ID)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "outside a session must fail: {out:?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `orion worktree <name>` from inside a session, end to end over real
/// processes: the CLI (what the model runs) creates the checkout in orion's
/// sibling layout and re-homes the row at once; the live PTY is left alone
/// until the turn's Stop hook — a tool hook still reporting the old
/// checkout's cwd in between must not drag the row back — and then respawns
/// inside the worktree.
#[tokio::test]
async fn orion_worktree_cli_relocates_the_session_when_the_turn_ends() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let env_dir = env.tmp.path().join("agent-env");
    std::fs::create_dir_all(&env_dir).unwrap();
    // Stand-in CLI: dump the ORION_* env its hooks would use, log where
    // each boot runs (to a file, and to its own screen), then park.
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nenv | grep '^ORION_' > '{d}'/$ORION_AGENT_ID.env\n\
             pwd >> '{d}'/$ORION_AGENT_ID.pwd\necho \"booted in $(pwd)\"\nexec sleep 600\n",
            d = env_dir.display()
        ),
    )
    .unwrap();
    make_executable(&script);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let main_worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 2,
            worktree: main_worktree.id.clone(),
            name: "agent-1".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(agent_id)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let agent_id = agent_id.clone();
    let agent_env = read_env_file(&env_dir.join(format!("{}.env", agent_id.0))).await;
    let port: u16 = agent_env[env::API_URL]
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let token = agent_env[env::API_TOKEN].clone();
    let pwd_log = env_dir.join(format!("{}.pwd", agent_id.0));
    let boots = |path: &Path| -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while boots(&pwd_log).is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "first boot never logged"
        );
        tokio::time::sleep(POLL_STEP).await;
    }

    // A client sits on the pane throughout — the TUI, showing the session
    // that is about to run `orion worktree`.
    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains("booted in")
    })
    .await;

    // A turn is under way — the one about to run the command.
    let hook = |event: &str| format!("/api/hooks/claude?agentId={}&hookEvent={event}", agent_id.0);
    let payload = format!(
        r#"{{"session_id":"s1","cwd":"{}","tool_name":"Bash"}}"#,
        repo.display()
    );
    let (status, _) = hook_post_json(port, &hook("UserPromptSubmit"), &token, &payload).await;
    assert_eq!(status, 200, "UserPromptSubmit");
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: orion_core::AgentStatus::Running, .. }
                if *agent == agent_id)
        })
    })
    .await;

    // The model obeys the guidance — `orion worktree feat x` (the space
    // slugifies) with the session's env.
    let out = agent_cli(&env, &agent_id, &["worktree", "feat", "x"]);
    assert!(out.status.success(), "orion worktree failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("feat-x") && stdout.contains("this turn ends"),
        "stdout: {stdout}"
    );

    // The row re-homes under the new checkout at once…
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.worktree_id != main_worktree.id)
        })
    })
    .await;
    let feat = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Worktree(w),
            } if w.branch == "feat-x" => Some(w.clone()),
            _ => None,
        })
        .expect("feat-x worktree upsert");
    assert!(
        feat.path.ends_with(".orion-worktrees/repo/feat-x"),
        "orion's hidden worktrees folder: {:?}",
        feat.path
    );
    assert!(feat.path.join(".git").exists(), "a real checkout");
    // …while the process is untouched: still the one boot, in the old checkout.
    assert_eq!(boots(&pwd_log).len(), 1, "no respawn before the turn ends");

    // Mid-turn the CLI's hooks keep reporting the old checkout's cwd; that
    // must not drag the row back. Then the Stop — same old cwd — ends the
    // turn and triggers the relocation.
    for event in ["PostToolUse", "Stop"] {
        let (status, _) = hook_post_json(port, &hook(event), &token, &payload).await;
        assert_eq!(status, 200, "{event}");
    }

    // The respawn: alive again under feat-x, booted inside it — and the
    // attached client follows it there with no second Attach: the daemon
    // rebinds the pane to the new PTY (a fresh Scrollback, then its output),
    // so the TUI never sits frozen on the old process's last frame.
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        let alive = evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.worktree_id == feat.id && a.alive)
        });
        alive
            && String::from_utf8_lossy(&collected_output(evs))
                .contains(".orion-worktrees/repo/feat-x")
    })
    .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::Scrollback { session, .. } if session == &sref)),
        "the rebind replays the new PTY's ring: {events:#?}"
    );
    // The turn's Stop did not finish the row on its way to the respawn:
    // the card would have dropped to the bottom of the grid and climbed
    // back once the relocated CLI's first hook landed. The respawn opens
    // on the relocation notice, so the row stays `running` throughout.
    assert!(
        !events.iter().any(|e| {
            matches!(e, ServerEvent::StatusChanged { agent, status: orion_core::AgentStatus::Finished, .. }
                if *agent == agent_id)
        }),
        "no finish between the Stop and the respawn: {events:#?}"
    );
    assert!(
        events.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.worktree_id == feat.id && a.alive
                    && a.status == orion_core::AgentStatus::Running)
        }),
        "the relocated row reads running: {events:#?}"
    );
    let deadline = tokio::time::Instant::now() + SLOW_TIMEOUT;
    loop {
        let b = boots(&pwd_log);
        if b.len() >= 2 {
            assert_eq!(b.len(), 2, "one respawn, not several: {b:?}");
            assert!(
                b[1].ends_with(".orion-worktrees/repo/feat-x"),
                "respawned inside the worktree: {b:?}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "respawn never booted in the worktree: {b:?}"
        );
        tokio::time::sleep(POLL_STEP).await;
    }

    // Already there now: a settled answer, and no second relocation.
    let out = agent_cli(&env, &agent_id, &["worktree", "feat-x"]);
    assert!(out.status.success(), "repeat must exit 0: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("already runs inside it"),
        "stdout: {stdout}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `TestEnv::make_repo` at a caller-chosen path, for tests that need two.
fn make_repo_at(repo: &Path) {
    std::fs::create_dir_all(repo).unwrap();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.email", "test@orion.dev"]);
    git(&["config", "user.name", "orion-test"]);
    std::fs::write(repo.join("README.md"), "# test\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "init"]);
}

/// Mark a freshly written stub script runnable.
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Subscribe a handshaken client and wait for its first `Snapshot`; returns
/// everything received up to and including it.
async fn subscribe(c: &mut UnixStream) -> Vec<ServerEvent> {
    write_frame(c, &ClientRequest::Subscribe).await.unwrap();
    read_events_until(c, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await
}

/// `orion spawn "<task>"` from inside a session, end to end over real
/// processes: the CLI (what the model runs) makes the daemon start a second
/// agent in the caller's worktree — booted at once, on the default name so
/// AUTO-TITLE applies, matching the caller's harness unless `--kind` names
/// another — while the caller's own process is left alone. The task itself
/// reaches argv only outside `ORION_AGENT_CMD`, so it is covered by the
/// registry's argv unit tests, not here.
#[tokio::test]
async fn orion_spawn_cli_starts_a_sibling_session_in_the_same_worktree() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let env_dir = env.tmp.path().join("agent-env");
    std::fs::create_dir_all(&env_dir).unwrap();
    // Stand-in CLI: record every boot by agent id, then park.
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nenv | grep '^ORION_' > '{d}'/$ORION_AGENT_ID.env\nexec sleep 600\n",
            d = env_dir.display()
        ),
    )
    .unwrap();
    make_executable(&script);
    let mut daemon = env.spawn_daemon_with_agent_cmd(script.to_str().unwrap());

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    subscribe(&mut c).await;
    let main_worktree = add_project_get_main_worktree(&mut c, &repo).await;

    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 2,
            worktree: main_worktree.id.clone(),
            name: "agent-1".into(),
            kind: AgentKind::Claude,
            custom_harness: None,
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 2).is_some()).await;
    let ServerEvent::Ack {
        created: Some(EntityId::Agent(caller)),
        ..
    } = find_ack(&events, 2).unwrap()
    else {
        panic!("CreateAgent failed: {events:#?}");
    };
    let caller = caller.clone();
    read_env_file(&env_dir.join(format!("{}.env", caller.0))).await;

    // The model obeys the guidance — `orion spawn fix the login redirect`
    // (the words join) with the session's env.
    let out = agent_cli(&env, &caller, &["spawn", "fix", "the", "login", "redirect"]);
    assert!(out.status.success(), "orion spawn failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("started a new session") && stdout.contains("carry on"),
        "stdout: {stdout}"
    );

    // A second row, in the caller's worktree, on the default name, live.
    let sibling_of = |evs: &[ServerEvent], kind: AgentKind| {
        evs.iter().find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Agent(a),
            } if a.id != caller
                && a.worktree_id == main_worktree.id
                && a.kind == kind
                && a.alive =>
            {
                Some(a.clone())
            }
            _ => None,
        })
    };
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        sibling_of(evs, AgentKind::Claude).is_some()
    })
    .await;
    let sibling = sibling_of(&events, AgentKind::Claude).unwrap();
    assert_eq!(sibling.name, "agent-2", "the first free default name");
    // …and its CLI really booted (the stub logged its own env).
    let sibling_env = read_env_file(&env_dir.join(format!("{}.env", sibling.id.0))).await;
    assert_eq!(sibling_env[env::AGENT_ID], sibling.id.0);
    // The caller was never respawned: still its one boot.
    assert_eq!(
        std::fs::read_dir(&env_dir).unwrap().count(),
        2,
        "exactly two boots: the caller's and the sibling's"
    );

    // `--kind` picks another harness (the stub stands in for every CLI).
    let out = agent_cli(
        &env,
        &caller,
        &["spawn", "--kind", "codex", "run the tests"],
    );
    assert!(out.status.success(), "orion spawn --kind failed: {out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("new codex session"),
        "stdout names the harness"
    );
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        sibling_of(evs, AgentKind::Codex).is_some()
    })
    .await;
    assert_eq!(
        sibling_of(&events, AgentKind::Codex).unwrap().name,
        "agent-3"
    );

    // A bad harness name and a blank task are the CLI's own refusals.
    let out = agent_cli(&env, &caller, &["spawn", "--kind", "gemini", "x"]);
    assert!(!out.status.success(), "unknown harness must fail: {out:?}");
    let out = agent_cli(&env, &caller, &["spawn", "   "]);
    assert!(!out.status.success(), "blank task must fail: {out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("task is empty"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = daemon.kill();
}

/// Run the `orion` CLI the way a hook would inside an agent session: the
/// test daemon's runtime dir plus the session's `ORION_AGENT_ID`.
fn agent_cli(env: &TestEnv, agent_id: &orion_core::AgentId, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_orion"))
        .args(args)
        .env(env::RUNTIME_DIR, &env.runtime_dir)
        .env(env::AGENT_ID, &agent_id.0)
        .output()
        .unwrap()
}

/// `orion add <dir>` and the bare `orion <dir>` shorthand: the one-shot CLI
/// resolves the path against its own cwd (the daemon's differs), registers
/// the repo over IPC, and surfaces daemon rejections as nonzero exits.
#[tokio::test]
async fn cli_add_project() {
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    subscribe(&mut c).await;

    let run_cli =
        |args: &[&str], cwd: &Path| env.cli().args(args).current_dir(cwd).output().unwrap();

    // `orion add .` from inside the repo: cwd-relative resolution, project
    // named after the directory.
    let out = run_cli(&["add", "."], &repo);
    assert!(out.status.success(), "add . failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("added project"), "stdout: {stdout}");
    let canon = repo.canonicalize().unwrap();
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Project(p) }
                if p.repo_path == canon && p.name == "repo")
        })
    })
    .await;

    // The same repo again: the daemon's dedupe comes back as a failure.
    let out = run_cli(&["add", repo.to_str().unwrap()], env.tmp.path());
    assert!(!out.status.success(), "duplicate add must fail: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("already added"), "stderr: {stderr}");

    // Bare `orion <dir>` shorthand on a second repo.
    let repo2 = env.tmp.path().join("repo2");
    std::fs::create_dir_all(&repo2).unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec!["commit", "--allow-empty", "-m", "init"],
    ] {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo2)
            .args(&args)
            .env("GIT_AUTHOR_NAME", "orion-test")
            .env("GIT_AUTHOR_EMAIL", "test@orion.dev")
            .env("GIT_COMMITTER_NAME", "orion-test")
            .env("GIT_COMMITTER_EMAIL", "test@orion.dev")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    }
    let out = run_cli(&[repo2.to_str().unwrap()], env.tmp.path());
    assert!(out.status.success(), "bare add failed: {out:?}");
    let canon2 = repo2.canonicalize().unwrap();
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Project(p) }
                if p.repo_path == canon2 && p.name == "repo2")
        })
    })
    .await;

    // A directory that isn't a git repo is rejected by the daemon.
    let plain = env.tmp.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let out = run_cli(&["add", plain.to_str().unwrap()], env.tmp.path());
    assert!(!out.status.success(), "non-repo add must fail: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not a git repository"), "stderr: {stderr}");

    // A path that doesn't exist fails client-side, before any IPC.
    let out = run_cli(&["add", "does-not-exist"], env.tmp.path());
    assert!(!out.status.success(), "missing dir must fail: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("does not exist"), "stderr: {stderr}");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// `curl` one Claude hook from inside an agent's own PTY, with the env the
/// daemon gave it — the path a real hook takes. `body` is the JSON payload.
fn hook_from_pty(event: &str, body: &str) -> Vec<u8> {
    format!(
        "curl -sS -m 3 -X POST -H \"Authorization: Bearer $ORION_API_TOKEN\" \
         -H 'Content-Type: application/json' -d '{body}' \
         \"$ORION_API_URL/api/hooks/claude?agentId=$ORION_AGENT_ID&hookEvent={event}\" >/dev/null\n"
    )
    .into_bytes()
}

/// The agent row `id` as the newest upsert for it in `events` carries it.
fn upserted_agent<'a>(
    events: &'a [ServerEvent],
    id: &orion_core::AgentId,
) -> Option<&'a orion_core::Agent> {
    events.iter().rev().find_map(|e| match e {
        ServerEvent::EntityUpserted {
            entity: Entity::Agent(a),
        } if &a.id == id => Some(a),
        _ => None,
    })
}

/// Where in `events` agent `id` changed to `status`, if it did.
fn status_change_at(
    events: &[ServerEvent],
    id: &orion_core::AgentId,
    status: orion_core::AgentStatus,
) -> Option<usize> {
    events.iter().position(|e| {
        matches!(e, ServerEvent::StatusChanged { agent, status: s, .. }
            if agent == id && *s == status)
    })
}

/// A Claude turn that stops on a usage limit fires `StopFailure`, not
/// `Stop`: the managed hook is installed, and its POST turns the row red
/// with the limit — Claude's own words — recorded on the row ahead of the
/// red edge, where a client that connects afterwards (a TUI restarted)
/// reads it off its Snapshot. The next prompt moves the session, and the
/// limit goes with the red. Any other API error ends the turn like a Stop.
#[tokio::test]
async fn stop_failure_on_a_usage_limit_turns_the_row_red_until_it_moves() {
    use orion_core::AgentStatus;
    let env = TestEnv::new();
    let repo = env.make_repo();
    let mut daemon = env.spawn_daemon();
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "limited", 2).await;

    let settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(repo.join(".claude/settings.local.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        settings["hooks"]["StopFailure"][0]["_orionManaged"],
        serde_json::json!(true),
        "the managed StopFailure hook is installed"
    );

    let sref = SessionRef::Agent(agent_id.clone());
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: sref.clone(),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let input = |data: Vec<u8>| ClientRequest::Input {
        session: sref.clone(),
        data,
    };

    write_frame(
        &mut c,
        &input(hook_from_pty(
            "UserPromptSubmit",
            r#"{"session_id":"sess-1","prompt":"go"}"#,
        )),
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        status_change_at(evs, &agent_id, AgentStatus::Running).is_some()
    })
    .await;

    write_frame(
        &mut c,
        &input(hook_from_pty(
            "StopFailure",
            r#"{"session_id":"sess-1","error":"rate_limit","last_assistant_message":"You have hit your session limit · resets 3:45pm"}"#,
        )),
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        status_change_at(evs, &agent_id, AgentStatus::NeedsFeedback).is_some()
    })
    .await;
    let limited = upserted_agent(&events, &agent_id).expect("the limit rides an upsert");
    let limit = limited.usage_limit.clone().expect("the limit is recorded");
    assert_eq!(limit.reason, orion_core::LimitReason::RateLimit);
    assert_eq!(
        limit.message.as_deref(),
        Some("You have hit your session limit · resets 3:45pm")
    );
    let recorded_at = events
        .iter()
        .position(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.id == agent_id && a.usage_limit.is_some())
        })
        .unwrap();
    assert!(
        recorded_at < status_change_at(&events, &agent_id, AgentStatus::NeedsFeedback).unwrap(),
        "the reason lands before the red edge: {events:#?}"
    );

    // A TUI started now reads the limit off its Snapshot.
    let mut c2 = connect(&env.sock()).await;
    handshake(&mut c2).await;
    let snapshot = subscribe(&mut c2).await;
    let Some(ServerEvent::Snapshot { agents, .. }) = snapshot.last() else {
        panic!("no snapshot: {snapshot:#?}");
    };
    let row = agents.iter().find(|a| a.id == agent_id).unwrap();
    assert_eq!(row.status, AgentStatus::NeedsFeedback);
    assert_eq!(row.limit_reached(), Some(&limit));
    drop(c2);

    // The next prompt moves the session: out of red, the limit with it.
    write_frame(
        &mut c,
        &input(hook_from_pty(
            "UserPromptSubmit",
            r#"{"session_id":"sess-1","prompt":"again"}"#,
        )),
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        upserted_agent(evs, &agent_id).is_some_and(|a| a.usage_limit.is_none())
    })
    .await;
    assert!(status_change_at(&events, &agent_id, AgentStatus::Running).is_some());

    // An API error that is not a limit ends the turn like a Stop.
    write_frame(
        &mut c,
        &input(hook_from_pty(
            "StopFailure",
            r#"{"session_id":"sess-1","error":"overloaded"}"#,
        )),
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        status_change_at(evs, &agent_id, AgentStatus::Finished).is_some()
    })
    .await;
    assert!(
        upserted_agent(&events, &agent_id).is_none_or(|a| a.usage_limit.is_none()),
        "{events:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// **Continue on**: a Claude session carried onto a second account — a
/// registry harness whose `env` points `CLAUDE_CONFIG_DIR` at its own
/// config dir. Its transcript and the folder beside it are copied to the
/// same place under that dir (the source kept), the row switches to the
/// harness, and the respawned CLI runs with that dir in its environment.
/// A move that has nothing to carry, or nowhere to carry it, is refused
/// before anything stops.
#[tokio::test]
async fn continue_on_carries_the_session_onto_the_other_account() {
    use orion_core::AgentStatus;
    let env = TestEnv::new();
    let repo = env.make_repo();
    let account_a = env.tmp.path().join("claude-a");
    let account_b = env.tmp.path().join("claude-b");
    env.write_config(
        &serde_json::json!({
            "claude_accounts": [{
                "id": "claude-b",
                "config_dir": account_b.to_str().unwrap(),
                "name": "Claude B",
            }]
        })
        .to_string(),
    );
    // The daemon's own Claude config dir is built-in Claude's account.
    let mut daemon = env.spawn_daemon_with(
        "/bin/sh",
        &[(env::CLAUDE_CONFIG_DIR, account_a.to_str().unwrap())],
    );
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "moving", 2).await;
    let fresh_id = create_agent_get_id(&mut c, &worktree.id, "fresh", 3).await;

    let sref = SessionRef::Agent(agent_id.clone());
    let attach = ClientRequest::Attach {
        session: sref.clone(),
        from_seq: None,
        cols: 120,
        rows: 30,
    };
    write_frame(&mut c, &attach).await.unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: hook_from_pty(
                "UserPromptSubmit",
                r#"{"session_id":"sid-1","prompt":"go"}"#,
            ),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        status_change_at(evs, &agent_id, AgentStatus::Running).is_some()
    })
    .await;
    let continue_on =
        |req_id: u64, id: &orion_core::AgentId, harness: &str| ClientRequest::ContinueAgentOn {
            req_id,
            id: id.clone(),
            harness: harness.into(),
            then: None,
        };
    let refusal = |events: &[ServerEvent], req_id: u64| match find_ack(events, req_id) {
        Some(ServerEvent::Error { message, .. }) => message.clone(),
        other => panic!("expected a refusal: {other:?}"),
    };

    // Its transcript is not written yet: nothing to move, nothing stops.
    write_frame(&mut c, &continue_on(10, &agent_id, "claude-b"))
        .await
        .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| find_ack(evs, 10).is_some()).await;
    assert!(
        refusal(&events, 10).contains("no transcript"),
        "{events:#?}"
    );
    // A session that never ran a turn has no conversation to carry.
    write_frame(&mut c, &continue_on(11, &fresh_id, "claude-b"))
        .await
        .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| find_ack(evs, 11).is_some()).await;
    assert!(
        refusal(&events, 11).contains("no conversation"),
        "{events:#?}"
    );
    // Codex is not a Claude account.
    write_frame(&mut c, &continue_on(12, &agent_id, "codex"))
        .await
        .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| find_ack(evs, 12).is_some()).await;
    assert!(refusal(&events, 12).contains("dialect"), "{events:#?}");

    let slug = account_a.join("projects").join("-repo");
    std::fs::create_dir_all(slug.join("sid-1").join("subagents")).unwrap();
    std::fs::write(slug.join("sid-1.jsonl"), "{\"type\":\"user\"}\n").unwrap();
    std::fs::write(
        slug.join("sid-1").join("subagents").join("agent-x.jsonl"),
        "{\"type\":\"assistant\"}\n",
    )
    .unwrap();

    write_frame(&mut c, &continue_on(13, &agent_id, "claude-b"))
        .await
        .unwrap();
    // The reply and the broadcast travel apart: wait for both.
    let events = read_events_until(&mut c, SPAWN_CHAIN_TIMEOUT, |evs| {
        matches!(find_ack(evs, 13), Some(ServerEvent::Error { .. }))
            || (find_ack(evs, 13).is_some()
                && upserted_agent(evs, &agent_id)
                    .is_some_and(|a| a.custom_harness.as_deref() == Some("claude-b")))
    })
    .await;
    assert!(
        matches!(find_ack(&events, 13), Some(ServerEvent::Ack { .. })),
        "{events:#?}"
    );
    let moved_slug = account_b.join("projects").join("-repo");
    assert_eq!(
        std::fs::read_to_string(moved_slug.join("sid-1.jsonl")).unwrap(),
        "{\"type\":\"user\"}\n"
    );
    assert_eq!(
        std::fs::read_to_string(moved_slug.join("sid-1/subagents/agent-x.jsonl")).unwrap(),
        "{\"type\":\"assistant\"}\n"
    );
    assert!(slug.join("sid-1.jsonl").is_file(), "the source is kept");
    let moved = upserted_agent(&events, &agent_id).expect("the row's upsert");
    assert_eq!(
        moved.kind,
        AgentKind::Claude,
        "an account's session is Claude's"
    );
    assert_eq!(moved.custom_harness.as_deref(), Some("claude-b"));
    assert_eq!(moved.name, "moving");
    assert_eq!(moved.session_id.as_deref(), Some("sid-1"));
    assert_eq!(moved.status, AgentStatus::Finished);
    assert!(!moved.unseen && moved.alive, "{moved:#?}");
    assert!(
        status_change_at(&events, &agent_id, AgentStatus::Finished).is_none(),
        "a move is an upsert, never the edge that rings the DONE SOUND"
    );

    // The respawned CLI runs under the account's own config dir.
    write_frame(&mut c, &attach).await.unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: b"echo \"CFG=[$CLAUDE_CONFIG_DIR]\"\n".to_vec(),
        },
    )
    .await
    .unwrap();
    let want = format!("CFG=[{}]", account_b.display());
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains(&want)
    })
    .await;

    // Already there: refused.
    write_frame(&mut c, &continue_on(14, &agent_id, "claude-b"))
        .await
        .unwrap();
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| find_ack(evs, 14).is_some()).await;
    assert!(
        refusal(&events, 14).contains("already runs on Claude B"),
        "{events:#?}"
    );

    // And back again: the default account takes it as cleanly — Claude
    // with no account beside it, the conversation where it began, the CLI
    // in the default dir.
    write_frame(&mut c, &continue_on(15, &agent_id, "claude"))
        .await
        .unwrap();
    let events = read_events_until(&mut c, SPAWN_CHAIN_TIMEOUT, |evs| {
        matches!(find_ack(evs, 15), Some(ServerEvent::Error { .. }))
            || (find_ack(evs, 15).is_some()
                && upserted_agent(evs, &agent_id).is_some_and(|a| a.custom_harness.is_none()))
    })
    .await;
    assert!(
        matches!(find_ack(&events, 15), Some(ServerEvent::Ack { .. })),
        "{events:#?}"
    );
    let back = upserted_agent(&events, &agent_id).expect("the row's upsert");
    assert_eq!(
        (back.kind, back.custom_harness.as_deref()),
        (AgentKind::Claude, None)
    );
    assert_eq!(back.session_id.as_deref(), Some("sid-1"));
    assert_eq!(
        std::fs::read_to_string(slug.join("sid-1.jsonl")).unwrap(),
        "{\"type\":\"user\"}\n"
    );
    write_frame(&mut c, &attach).await.unwrap();
    write_frame(
        &mut c,
        &ClientRequest::Input {
            session: sref.clone(),
            data: b"echo \"CFG=[$CLAUDE_CONFIG_DIR]\"\n".to_vec(),
        },
    )
    .await
    .unwrap();
    let want = format!("CFG=[{}]", account_a.display());
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        String::from_utf8_lossy(&collected_output(evs)).contains(&want)
    })
    .await;

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// Two Claude accounts at once, through a daemon restart: a session on the
/// default account and one on another run side by side, each `claude` in
/// its own config dir; the daemon goes down mid-turn, and the next one
/// brings both back with `--resume` of their own conversations, each still
/// in its own dir — the rows stored as Claude, the second with its
/// account beside.
#[tokio::test]
async fn both_accounts_run_at_once_and_resume_after_a_restart() {
    use orion_core::AgentStatus;
    let env = TestEnv::new();
    let repo = env.make_repo();
    let dir = env.tmp.path().to_path_buf();
    let account_a = dir.join("claude-a");
    let account_b = dir.join("claude-b");
    env.write_config(
        &serde_json::json!({
            "claude_accounts": [{"id": "claude-b", "config_dir": account_b.to_str().unwrap()}]
        })
        .to_string(),
    );
    // The rc file's `claude`: each run records its config dir and argv,
    // and the env its hooks would post with, then waits like a CLI.
    let rc = dir.join("rc.sh");
    std::fs::write(
        &rc,
        format!(
            concat!(
                "claude() {{\n",
                "  args=$(printf '%s ' \"$@\" | tr '\\n' ' ')\n",
                "  echo \"CFG=$CLAUDE_CONFIG_DIR ARGS=$args\" >> '{d}/runs-'\"$ORION_AGENT_ID\"\n",
                "  env > '{d}/env-'\"$ORION_AGENT_ID\"\n",
                "  exec sleep 600\n",
                "}}\n",
            ),
            d = dir.display()
        ),
    )
    .unwrap();
    let shell = dir.join("accounts-shell.sh");
    std::fs::write(
        &shell,
        format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\nexport PATH\nexec /bin/bash -c \". '{}'; $4\"\n",
            rc.display()
        ),
    )
    .unwrap();
    make_executable(&shell);
    let daemon_env = [(env::CLAUDE_CONFIG_DIR, account_a.to_str().unwrap())];
    let mut daemon = env.spawn_daemon_in(&shell, None, &daemon_env);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let on_a = create_agent_get_id(&mut c, &worktree.id, "on-a", 2).await;
    write_frame(
        &mut c,
        &ClientRequest::CreateAgent {
            mode: Default::default(),
            req_id: 3,
            worktree: worktree.id.clone(),
            name: "on-b".into(),
            kind: AgentKind::Claude,
            custom_harness: Some("claude-b".into()),
            model: None,
            effort: None,
            auto_title: false,
            starting_prompt: None,
            automation: None,
        },
    )
    .await
    .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, 3).is_some()).await;
    let Some(ServerEvent::Ack {
        created: Some(EntityId::Agent(on_b)),
        ..
    }) = find_ack(&events, 3)
    else {
        panic!("CreateAgent on claude-b failed: {events:#?}");
    };
    let on_b = on_b.clone();

    // Both run at once, each in its own config dir.
    let runs = |id: &orion_core::AgentId| dir.join(format!("runs-{}", id.as_str()));
    let lines_of = |id: &orion_core::AgentId| -> Vec<String> {
        std::fs::read_to_string(runs(id))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    let wait_lines = |id: orion_core::AgentId, n: usize| {
        let path = runs(&id);
        async move {
            let deadline = tokio::time::Instant::now() + SLOW_TIMEOUT;
            loop {
                let count = std::fs::read_to_string(&path)
                    .map(|s| s.lines().count())
                    .unwrap_or(0);
                if count >= n {
                    return;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{path:?} never had {n} runs"
                );
                tokio::time::sleep(POLL_STEP).await;
            }
        }
    };
    wait_lines(on_a.clone(), 1).await;
    wait_lines(on_b.clone(), 1).await;
    let first_a = &lines_of(&on_a)[0];
    let first_b = &lines_of(&on_b)[0];
    assert!(
        first_a.starts_with(&format!("CFG={} ", account_a.display())),
        "{first_a}"
    );
    assert!(
        first_b.starts_with(&format!("CFG={} ", account_b.display())),
        "{first_b}"
    );
    assert!(!first_a.contains("--resume") && !first_b.contains("--resume"));

    // A turn on each: its session id, and the transcript in its own dir.
    let hooks = read_env_file(&dir.join(format!("env-{}", on_a.as_str()))).await;
    let port: u16 = hooks[env::API_URL]
        .rsplit(':')
        .next()
        .unwrap()
        .trim_end_matches('/')
        .parse()
        .unwrap();
    let token = hooks[env::API_TOKEN].clone();
    for (id, sid, account) in [(&on_a, "sid-a", &account_a), (&on_b, "sid-b", &account_b)] {
        let slug = account.join("projects").join("-repo");
        std::fs::create_dir_all(&slug).unwrap();
        std::fs::write(slug.join(format!("{sid}.jsonl")), "{\"type\":\"user\"}\n").unwrap();
        let (status, _) = hook_post_json(
            port,
            &format!(
                "/api/hooks/claude?agentId={}&hookEvent=UserPromptSubmit",
                id.as_str()
            ),
            &token,
            &format!(r#"{{"session_id":"{sid}","prompt":"go"}}"#),
        )
        .await;
        assert_eq!(status, 200);
    }
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        status_change_at(evs, &on_a, AgentStatus::Running).is_some()
            && status_change_at(evs, &on_b, AgentStatus::Running).is_some()
    })
    .await;
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);

    // The next daemon brings both back mid-turn: each resumes its own
    // conversation in its own dir.
    let mut daemon = env.spawn_daemon_in(&shell, None, &daemon_env);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    wait_lines(on_a.clone(), 2).await;
    wait_lines(on_b.clone(), 2).await;
    let again_a = &lines_of(&on_a)[1];
    let again_b = &lines_of(&on_b)[1];
    assert!(
        again_a.starts_with(&format!("CFG={} ", account_a.display()))
            && again_a.contains("--resume sid-a"),
        "{again_a}"
    );
    assert!(
        again_b.starts_with(&format!("CFG={} ", account_b.display()))
            && again_b.contains("--resume sid-b"),
        "{again_b}"
    );
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    let Some(ServerEvent::Snapshot { agents, .. }) = events
        .iter()
        .find(|e| matches!(e, ServerEvent::Snapshot { .. }))
    else {
        unreachable!()
    };
    let row = |id: &orion_core::AgentId| agents.iter().find(|a| &a.id == id).unwrap();
    assert_eq!(
        (row(&on_a).kind, row(&on_a).custom_harness.as_deref()),
        (AgentKind::Claude, None)
    );
    assert_eq!(
        (row(&on_b).kind, row(&on_b).custom_harness.as_deref()),
        (AgentKind::Claude, Some("claude-b"))
    );
    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// A stand-in Slack for the PHONE BRIDGE: the Web API on a local axum
/// server (`ORION_SLACK_API_URL`), whose `apps.connections.open` hands out
/// a local websocket playing Socket Mode. Every Web API call is recorded;
/// the test pushes envelopes down the socket and reads the acks back.
struct FakeSlack {
    base_url: String,
    calls: std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value, String)>>>,
    acks: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    envelopes: tokio::sync::mpsc::UnboundedSender<String>,
    connected: std::sync::Arc<tokio::sync::Notify>,
}

const FAKE_TOKENS: &str = "xapp-fake,xoxb-fake,xoxp-fake";
/// An env value `spawn_daemon_in` takes as "remove this variable".
const UNSET: &str = "\0unset";

/// With Slack connected, a plain DM goes to the CHECK-IN AGENT: `⏳ On
/// it…` in its thread at once, and a session named `check-in` (tagged
/// `checkin`) started on it in the project's main checkout. `waiting`
/// alone still re-sends what waits.
#[tokio::test]
async fn a_dm_reaches_the_check_in_agent() {
    let slack = FakeSlack::start().await;
    let env = TestEnv::new();
    let repo = env.make_repo();
    env.write_config(r#"{"away": {"quiet": null}}"#);
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
    make_executable(&script);
    let _daemon = env.spawn_daemon_with(
        script.to_str().unwrap(),
        &[
            (env::SLACK_API_URL, &slack.base_url),
            (env::SLACK_TOKENS, FAKE_TOKENS),
            (env::AWAY_POLL_MS, "0"),
            (env::NO_CHECKIN, UNSET),
        ],
    );
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    tokio::time::timeout(SLOW_TIMEOUT, slack.connected.notified())
        .await
        .expect("the daemon never opened Socket Mode");
    let dm = |envelope: &str, text: &str, ts: &str| {
        serde_json::json!({
            "envelope_id": envelope,
            "type": "events_api",
            "payload": {"type": "event_callback", "event_id": envelope, "event": {
                "type": "message", "channel": "DPHONE", "channel_type": "im",
                "user": "UME", "text": text, "ts": ts,
            }}
        })
    };

    slack.send(dm("env-0", "waiting", "1990.000100"));
    slack
        .wait_for("nothing is waiting", |calls| {
            calls
                .iter()
                .any(|(_, b)| b["text"] == "Nothing is waiting for you.")
        })
        .await;

    slack.send(dm("env-1", "@orion what's running?", "1991.000100"));
    slack
        .wait_for("the placeholder in the DM's thread", |calls| {
            calls.iter().any(|(m, b)| {
                m == "chat.postMessage"
                    && b["thread_ts"] == "1991.000100"
                    && b["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("⏳ On it"))
            })
        })
        .await;
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(e, ServerEvent::EntityUpserted { entity: Entity::Agent(a) }
                if a.name == "check-in")
        })
    })
    .await;
    let agent = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::EntityUpserted {
                entity: Entity::Agent(a),
            } if a.name == "check-in" => Some(a.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(agent.automation.as_deref(), Some("checkin"));
    assert_eq!(agent.worktree_id, worktree.id);
}

impl FakeSlack {
    async fn start() -> FakeSlack {
        use axum::extract::{Path as UrlPath, State};
        use futures_util::{SinkExt, StreamExt};
        use std::sync::{Arc, Mutex};

        let ws = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_url = format!("ws://{}/socket", ws.local_addr().unwrap());
        let (envelopes, mut queued) = tokio::sync::mpsc::unbounded_channel::<String>();
        let acks = Arc::new(Mutex::new(Vec::new()));
        let connected = Arc::new(tokio::sync::Notify::new());
        {
            let (acks, connected) = (acks.clone(), connected.clone());
            tokio::spawn(async move {
                let (stream, _) = ws.accept().await.unwrap();
                let socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let (mut tx, mut rx) = socket.split();
                use tokio_tungstenite::tungstenite::Message;
                tx.send(Message::Text(r#"{"type":"hello"}"#.into()))
                    .await
                    .unwrap();
                connected.notify_one();
                loop {
                    tokio::select! {
                        Some(frame) = queued.recv() => {
                            if tx.send(Message::Text(frame.into())).await.is_err() {
                                return;
                            }
                        }
                        frame = rx.next() => match frame {
                            Some(Ok(Message::Text(text))) => {
                                acks.lock().unwrap().push(text.to_string())
                            }
                            Some(Ok(_)) => {}
                            _ => return,
                        },
                    }
                }
            });
        }

        type Calls = Arc<Mutex<Vec<(String, serde_json::Value, String)>>>;
        let calls: Calls = Arc::new(Mutex::new(Vec::new()));
        let next_ts = Arc::new(std::sync::atomic::AtomicU64::new(1000));
        let app = axum::Router::new()
            .route(
                "/{method}",
                axum::routing::post(
                    |State((calls, next_ts, ws_url)): State<(
                        Calls,
                        Arc<std::sync::atomic::AtomicU64>,
                        String,
                    )>,
                     UrlPath(method): UrlPath<String>,
                     headers: axum::http::HeaderMap,
                     body: axum::body::Bytes| async move {
                        let bearer = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .trim_start_matches("Bearer ")
                            .to_string();
                        let body: serde_json::Value =
                            serde_json::from_slice(&body).unwrap_or_default();
                        calls
                            .lock()
                            .unwrap()
                            .push((method.clone(), body, bearer.clone()));
                        let reply = match method.as_str() {
                            "auth.test" if bearer == "xoxp-fake" => {
                                serde_json::json!({"ok": true, "user_id": "UME", "team": "Acme"})
                            }
                            "auth.test" if bearer == "xoxb-fake" => {
                                serde_json::json!({"ok": true, "user_id": "UBOT", "team": "Acme"})
                            }
                            "conversations.open" => {
                                serde_json::json!({"ok": true, "channel": {"id": "DPHONE"}})
                            }
                            "apps.connections.open" if bearer == "xapp-fake" => {
                                serde_json::json!({"ok": true, "url": ws_url})
                            }
                            "chat.postMessage" => {
                                let n = next_ts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                serde_json::json!({"ok": true, "ts": format!("{n}.000100")})
                            }
                            "chat.update" | "views.open" => serde_json::json!({"ok": true}),
                            _ => serde_json::json!({"ok": false, "error": "invalid_auth"}),
                        };
                        axum::Json(reply)
                    },
                ),
            )
            .with_state((calls.clone(), next_ts, ws_url));
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", http.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(http, app).await.unwrap() });
        FakeSlack {
            base_url,
            calls,
            acks,
            envelopes,
            connected,
        }
    }

    /// The `chat.*` calls so far, as (method, body).
    fn chats(&self) -> Vec<(String, serde_json::Value)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, _)| m.starts_with("chat."))
            .map(|(m, b, _)| (m.clone(), b.clone()))
            .collect()
    }

    /// The modals opened so far: each `views.open`'s view.
    fn views(&self) -> Vec<serde_json::Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, _)| m == "views.open")
            .map(|(_, b, _)| b["view"].clone())
            .collect()
    }

    /// The `chat.update`s on message `ts` so far: each one's `text`.
    fn updates(&self, ts: &str) -> Vec<String> {
        self.chats()
            .into_iter()
            .filter(|(m, b)| m == "chat.update" && b["ts"] == ts)
            .map(|(_, b)| b["text"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    /// The phone messages posted so far: `chat.postMessage` with no thread.
    fn posted(&self) -> Vec<serde_json::Value> {
        self.chats()
            .into_iter()
            .filter(|(m, b)| m == "chat.postMessage" && b["thread_ts"].is_null())
            .map(|(_, b)| b)
            .collect()
    }

    /// The phone messages posted so far — `chat.postMessage` with blocks —
    /// each with the `ts` the fake handed it.
    fn cards(&self) -> Vec<(String, serde_json::Value)> {
        self.chats()
            .into_iter()
            .filter(|(m, _)| m == "chat.postMessage")
            .enumerate()
            .filter(|(_, (_, b))| !b["blocks"].is_null())
            .map(|(n, (_, b))| (format!("{}.000100", 1000 + n), b))
            .collect()
    }

    /// The `chat.update`s on message `ts` so far: each one's blocks.
    fn updated_blocks(&self, ts: &str) -> Vec<serde_json::Value> {
        self.chats()
            .into_iter()
            .filter(|(m, b)| m == "chat.update" && b["ts"] == ts)
            .map(|(_, b)| b["blocks"].clone())
            .collect()
    }

    /// Wait for `pred` over the `chat.*` calls.
    async fn wait_for(
        &self,
        what: &str,
        mut pred: impl FnMut(&[(String, serde_json::Value)]) -> bool,
    ) {
        let deadline = tokio::time::Instant::now() + SLOW_TIMEOUT;
        while !pred(&self.chats()) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "fake Slack never saw {what}; calls: {:#?}",
                self.chats()
            );
            tokio::time::sleep(POLL_STEP).await;
        }
    }

    fn send(&self, envelope: serde_json::Value) {
        self.envelopes.send(envelope.to_string()).unwrap();
    }
}

/// The text of each block, as the phone shows it: buttons as `[a|b]`.
fn block_texts(blocks: &serde_json::Value) -> Vec<String> {
    blocks
        .as_array()
        .unwrap()
        .iter()
        .map(|b| match b["type"].as_str().unwrap() {
            "actions" => format!(
                "[{}]",
                b["elements"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e["text"]["text"].as_str().unwrap())
                    .collect::<Vec<_>>()
                    .join("|")
            ),
            "context" => b["elements"][0]["text"].as_str().unwrap().to_string(),
            _ => b["text"]["text"].as_str().unwrap().to_string(),
        })
        .collect()
}

/// THE PHONE BRIDGE end to end, against a fake Slack. Away by hand, a
/// session that asks a question posts one DM in the 5.4 layout — its
/// whole last response, the question, a button per option and `Type an
/// answer…`. A button press comes back down Socket Mode and its digit
/// reaches the PTY; the DM is updated to `✓ Sent: Green · working again`.
/// The next question is answered by a thread reply, which reaches the PTY
/// as the question's own-words keystrokes and the TUI as a
/// `SlackMessage`. The third is answered at the desk, and its DM is
/// updated to say "Answered in Orion", its buttons gone. The fourth asks
/// two questions, one a multi-select: `Answer…` opens a modal with radio
/// buttons and checkboxes, its submit types both answers into the dialog
/// and submits the review, and the same submit again is refused inside
/// the modal.
#[tokio::test]
async fn a_waiting_session_reaches_the_phone_and_the_phone_answers_it() {
    let slack = FakeSlack::start().await;
    let env = TestEnv::new();
    let repo = env.make_repo();
    // No quiet hours: the test runs at any time of day.
    env.write_config(r#"{"away": {"quiet": null}}"#);
    let transcript = env.tmp.path().join("transcript.jsonl");
    std::fs::write(
        &transcript,
        serde_json::json!({"type": "assistant", "message": {"id": "m1", "role": "assistant",
            "content": [{"type": "text", "text": "I checked **both** palettes.\n\nRed is louder."}]}})
        .to_string()
            + "\n",
    )
    .unwrap();
    let ask = env.tmp.path().join("ask.json");
    std::fs::write(
        &ask,
        serde_json::json!({
            "session_id": "sess-1",
            "hook_event_name": "PreToolUse",
            "transcript_path": transcript,
            "tool_name": "AskUserQuestion",
            "tool_input": {"questions": [{
                "question": "Which color do you like?",
                "multiSelect": false,
                "options": [{"label": "Red"}, {"label": "Green"}]
            }]}
        })
        .to_string(),
    )
    .unwrap();
    let ask_two = env.tmp.path().join("ask_two.json");
    std::fs::write(
        &ask_two,
        serde_json::json!({
            "session_id": "sess-1",
            "hook_event_name": "PreToolUse",
            "transcript_path": transcript,
            "tool_name": "AskUserQuestion",
            "tool_input": {"questions": [
                {"question": "Which color do you like?", "header": "Color", "multiSelect": false,
                 "options": [{"label": "Red"}, {"label": "Green"}]},
                {"question": "Which fruits do you like?", "header": "Fruits", "multiSelect": true,
                 "options": [{"label": "Apple"}, {"label": "Pear"}, {"label": "Mango"}]}
            ]}
        })
        .to_string(),
    )
    .unwrap();
    let answered = env.tmp.path().join("answered.json");
    std::fs::write(
        &answered,
        r#"{"session_id":"sess-1","hook_event_name":"PostToolUse","tool_name":"AskUserQuestion"}"#,
    )
    .unwrap();
    // Asks, reads one key (the button's digit), asks again and reads a
    // line (the thread reply), asks a third time and reads a line (the
    // desk's answer), then asks two questions and reads the seven bytes
    // that answer both (`2`, `1`, `3`, →, `1`, the escape shown as `E`);
    // each answer ends its wait.
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             hook() {{ curl -sS -m 3 -X POST -H \"Authorization: Bearer $ORION_API_TOKEN\" \
             -H 'Content-Type: application/json' --data-binary @\"$1\" \
             \"$ORION_API_URL/api/hooks/claude?agentId=$ORION_AGENT_ID&hookEvent=$2\" >/dev/null; }}\n\
             stty -icanon min 1\n\
             hook '{ask}' PreToolUse\n\
             c=$(dd bs=1 count=1 2>/dev/null); echo \"PICKED:$c\"\n\
             hook '{answered}' PostToolUse\n\
             stty icanon\n\
             hook '{ask}' PreToolUse\n\
             read line; echo \"GOT:$line\"\n\
             hook '{answered}' PostToolUse\n\
             hook '{ask}' PreToolUse\n\
             read line; echo \"DESK:$line\"\n\
             hook '{answered}' PostToolUse\n\
             stty -icanon min 1\n\
             hook '{ask_two}' PreToolUse\n\
             k=$(dd bs=1 count=7 2>/dev/null | tr '\\033' E); echo \"BOTH:$k\"\n\
             hook '{answered}' PostToolUse\n\
             sleep 30\n",
            ask = ask.display(),
            ask_two = ask_two.display(),
            answered = answered.display(),
        ),
    )
    .unwrap();
    make_executable(&script);
    let mut daemon = env.spawn_daemon_with(
        script.to_str().unwrap(),
        &[
            (env::SLACK_API_URL, &slack.base_url),
            (env::SLACK_TOKENS, FAKE_TOKENS),
            (env::AWAY_POLL_MS, "0"),
        ],
    );

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    // Signed in, and Socket Mode open.
    tokio::time::timeout(SLOW_TIMEOUT, slack.connected.notified())
        .await
        .expect("the daemon never opened Socket Mode");
    write_frame(
        &mut c,
        &ClientRequest::SetAway {
            on: true,
            keep_awake: true,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                ServerEvent::AwayChanged {
                    away: true,
                    by_hand: true,
                    ..
                }
            )
        })
    })
    .await;

    let agent_id = create_agent_get_id(&mut c, &worktree.id, "pick a colour", 2).await;
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: SessionRef::Agent(agent_id.clone()),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();

    // ---- one DM, in the 5.4 layout ----
    slack
        .wait_for("the first phone message", |calls| {
            calls.iter().any(|(m, _)| m == "chat.postMessage")
        })
        .await;
    let first = slack.posted();
    assert_eq!(first.len(), 1, "one message: {first:#?}");
    let first = &first[0];
    assert_eq!(first["channel"], "DPHONE");
    let texts = block_texts(&first["blocks"]);
    assert!(
        texts[0].starts_with("● Agent · repo · ")
            && texts[0].len() == "● Agent · repo · 10:42".len(),
        "{texts:?}"
    );
    assert_eq!(
        texts[1..],
        [
            "pick a colour",
            "I checked *both* palettes.\n\nRed is louder.",
            "*Which color do you like?*",
            "[Red|Green|Type an answer…]",
            "or reply in this thread",
        ]
    );
    let first_ts = slack
        .chats()
        .iter()
        .position(|(m, _)| m == "chat.postMessage")
        .map(|n| format!("{}.000100", 1000 + n))
        .unwrap();

    // ---- a button press reaches the PTY ----
    slack.send(serde_json::json!({
        "envelope_id": "env-1",
        "type": "interactive",
        "payload": {
            "type": "block_actions",
            "user": {"id": "UME"},
            "container": {"type": "message", "message_ts": first_ts, "channel_id": "DPHONE"},
            "actions": [{"action_id": "orion_option_1", "value": "1"}]
        }
    }));
    let mut seen = Vec::new();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        seen = collected_output(evs);
        String::from_utf8_lossy(&seen).contains("PICKED:2")
    })
    .await;
    slack
        .wait_for("✓ Sent on the first message", |_| {
            slack.updates(&first_ts) == ["✓ Sent: Green · working again"]
        })
        .await;

    // ---- the next question, answered by a thread reply ----
    slack
        .wait_for("the second phone message", |_| slack.posted().len() == 2)
        .await;
    let second_ts = slack
        .chats()
        .iter()
        .filter(|(m, _)| m == "chat.postMessage")
        .count();
    let second_ts = format!("{}.000100", 1000 + second_ts - 1);
    slack.send(serde_json::json!({
        "envelope_id": "env-2",
        "type": "events_api",
        "payload": {
            "type": "event_callback",
            "event_id": "Ev2",
            "event": {
                "type": "message", "channel": "DPHONE", "channel_type": "im",
                "user": "UME", "text": "purple", "ts": "1999.000200",
                "thread_ts": second_ts
            }
        }
    }));
    let events = read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        seen = collected_output(evs);
        String::from_utf8_lossy(&seen).contains("GOT:3purple")
    })
    .await;
    assert!(
        events.iter().any(|e| matches!(e,
            ServerEvent::SlackMessage { channel, text, thread_ts: Some(thread), .. }
                if channel == "DPHONE" && text == "purple" && *thread == second_ts)),
        "the reply also reaches the TUI as a SlackMessage"
    );
    slack
        .wait_for("✓ Sent on the second message", |_| {
            slack.updates(&second_ts) == ["✓ Sent: purple · working again"]
        })
        .await;

    // ---- the third, answered at the desk ----
    slack
        .wait_for("the third phone message", |_| slack.posted().len() == 3)
        .await;
    let third_ts = slack
        .chats()
        .iter()
        .filter(|(m, _)| m == "chat.postMessage")
        .count();
    let third_ts = format!("{}.000100", 1000 + third_ts - 1);
    write_frame(
        &mut c,
        &ClientRequest::Answer {
            req_id: 9,
            id: agent_id.clone(),
            answer: orion_core::Answer::Text("desk".into()),
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        seen = collected_output(evs);
        String::from_utf8_lossy(&seen).contains("DESK:3desk")
    })
    .await;
    slack
        .wait_for("Answered in Orion on the third", |_| {
            !slack.updates(&third_ts).is_empty()
        })
        .await;
    let chats = slack.chats();
    let (_, update) = chats
        .iter()
        .find(|(m, b)| m == "chat.update" && b["ts"] == third_ts.as_str())
        .unwrap();
    let texts = block_texts(&update["blocks"]);
    assert_eq!(texts.last().unwrap(), "✓ Answered in Orion");
    assert!(
        texts.iter().all(|t| !t.starts_with('[')),
        "no buttons: {texts:?}"
    );
    assert!(
        chats
            .iter()
            .all(|(m, b)| m != "chat.postMessage" || b["thread_ts"].is_null()),
        "nothing is posted in a thread: {chats:#?}"
    );

    // ---- two questions, answered in one modal ----
    slack
        .wait_for("the fourth phone message", |_| slack.posted().len() == 4)
        .await;
    let fourth = slack.posted().pop().unwrap();
    assert_eq!(
        block_texts(&fourth["blocks"])[3..],
        [
            "*Which color do you like?*",
            "• Red\n• Green",
            "*Which fruits do you like?* _(pick any)_",
            "• Apple\n• Pear\n• Mango",
            "[Answer…]",
            "or reply in this thread",
        ]
    );
    let fourth_ts = slack
        .chats()
        .iter()
        .filter(|(m, _)| m == "chat.postMessage")
        .count();
    let fourth_ts = format!("{}.000100", 1000 + fourth_ts - 1);
    slack.send(serde_json::json!({
        "envelope_id": "env-3",
        "type": "interactive",
        "payload": {
            "type": "block_actions",
            "user": {"id": "UME"},
            "trigger_id": "trigger-1",
            "container": {"type": "message", "message_ts": fourth_ts, "channel_id": "DPHONE"},
            "actions": [{"action_id": "orion_answer_modal", "value": "answer"}]
        }
    }));
    let deadline = tokio::time::Instant::now() + SLOW_TIMEOUT;
    while slack.views().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "no views.open");
        tokio::time::sleep(POLL_STEP).await;
    }
    let view = slack.views().pop().unwrap();
    let opened = slack
        .calls
        .lock()
        .unwrap()
        .iter()
        .find(|(m, _, _)| m == "views.open")
        .map(|(_, b, bearer)| (b["trigger_id"].clone(), bearer.clone()))
        .unwrap();
    assert_eq!(opened, (serde_json::json!("trigger-1"), "xoxb-fake".into()));
    assert_eq!(view["private_metadata"], format!("DPHONE:{fourth_ts}"));
    let kinds: Vec<_> = view["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["element"]["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        kinds,
        [
            "radio_buttons",
            "plain_text_input",
            "checkboxes",
            "plain_text_input"
        ]
    );
    let submit = |envelope: &str| {
        let mut view = view.clone();
        view["state"] = serde_json::json!({"values": {
            "orion_q_0": {"pick": {"type": "radio_buttons", "selected_option": {"value": "1"}}},
            "orion_t_0": {"text": {"type": "plain_text_input", "value": null}},
            "orion_q_1": {"pick": {"type": "checkboxes",
                "selected_options": [{"value": "0"}, {"value": "2"}]}},
            "orion_t_1": {"text": {"type": "plain_text_input", "value": null}},
        }});
        serde_json::json!({
            "envelope_id": envelope,
            "type": "interactive",
            "payload": {"type": "view_submission", "user": {"id": "UME"}, "view": view}
        })
    };
    slack.send(submit("env-4"));
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        seen = collected_output(evs);
        String::from_utf8_lossy(&seen).contains("BOTH:213E[C1")
    })
    .await;
    slack
        .wait_for("✓ Sent on the fourth message", |_| {
            slack.updates(&fourth_ts) == ["✓ Sent: Green; Apple, Mango · working again"]
        })
        .await;
    // The same submit again: refused inside the modal, by its ack.
    slack.send(submit("env-5"));
    let deadline = tokio::time::Instant::now() + SLOW_TIMEOUT;
    let refused = loop {
        let acks = slack.acks.lock().unwrap().clone();
        if let Some(ack) = acks.iter().find(|a| a.contains("env-5")) {
            break serde_json::from_str::<serde_json::Value>(ack).unwrap();
        }
        assert!(tokio::time::Instant::now() < deadline, "no ack for env-5");
        tokio::time::sleep(POLL_STEP).await;
    };
    assert_eq!(
        refused["payload"],
        serde_json::json!({"response_action": "errors",
            "errors": {"orion_q_0": "This one was already answered"}})
    );
    // Every envelope was acknowledged by its id.
    let acks = slack.acks.lock().unwrap().clone();
    assert!(
        acks.contains(&r#"{"envelope_id":"env-1"}"#.to_string()),
        "{acks:?}"
    );
    for good in ["env-2", "env-3", "env-4"] {
        assert!(
            acks.contains(&format!(r#"{{"envelope_id":"{good}"}}"#)),
            "{acks:?}"
        );
    }

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// THE PHONE BRIDGE when an answer goes astray, against a fake Slack. A
/// plain DM with nothing waiting says so. A button press that leaves the
/// session waiting on the same question gets its buttons back under "That
/// didn't take", and a second press goes in. A plan the session puts up
/// while still red over that question gets its own message; a question
/// it asks while still red over the plan moves the plan's message on and
/// posts below it. A plain DM then posts the open message again at the
/// foot of the DM — nothing typed into the session — and a reply in the
/// new one's thread answers it.
#[tokio::test]
async fn a_lost_answer_and_a_newer_question_reach_the_phone() {
    let slack = FakeSlack::start().await;
    let env = TestEnv::new();
    let repo = env.make_repo();
    env.write_config(r#"{"away": {"quiet": null}}"#);
    let transcript = env.tmp.path().join("transcript.jsonl");
    std::fs::write(
        &transcript,
        serde_json::json!({"type": "assistant", "message": {"id": "m1", "role": "assistant",
            "content": [{"type": "text", "text": "Looking."}]}})
        .to_string()
            + "\n",
    )
    .unwrap();
    let hook_file = |name: &str, tool: &str, input: serde_json::Value| {
        let path = env.tmp.path().join(name);
        std::fs::write(
            &path,
            serde_json::json!({
                "session_id": "sess-1",
                "hook_event_name": "PreToolUse",
                "transcript_path": transcript,
                "tool_name": tool,
                "tool_input": input,
            })
            .to_string(),
        )
        .unwrap();
        path
    };
    let ask = hook_file(
        "ask.json",
        "AskUserQuestion",
        serde_json::json!({"questions": [{"question": "Which color do you like?",
            "multiSelect": false, "options": [{"label": "Red"}, {"label": "Green"}]}]}),
    );
    let plan = hook_file(
        "plan.json",
        "ExitPlanMode",
        serde_json::json!({"plan": "1. Back up\n2. Migrate"}),
    );
    let ask_two = hook_file(
        "ask_two.json",
        "AskUserQuestion",
        serde_json::json!({"questions": [
            {"question": "Which color do you like?", "multiSelect": false,
             "options": [{"label": "Red"}, {"label": "Green"}]},
            {"question": "Which fruits do you like?", "multiSelect": true,
             "options": [{"label": "Apple"}, {"label": "Pear"}]}
        ]}),
    );
    let go = |n: u8| env.tmp.path().join(format!("go{n}"));
    // Waits to be let go, asks, reads two keys (a press that doesn't take,
    // then one that does) without the hook that would end the wait, puts
    // a plan up, waits again, then asks two questions — all while red.
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             hook() {{ curl -sS -m 3 -X POST -H \"Authorization: Bearer $ORION_API_TOKEN\" \
             -H 'Content-Type: application/json' --data-binary @\"$1\" \
             \"$ORION_API_URL/api/hooks/claude?agentId=$ORION_AGENT_ID&hookEvent=$2\" >/dev/null; }}\n\
             stty -icanon min 1\n\
             while [ ! -f '{go0}' ]; do sleep 0.1; done\n\
             hook '{ask}' PreToolUse\n\
             c=$(dd bs=1 count=1 2>/dev/null); echo \"PICKED:$c\"\n\
             c=$(dd bs=1 count=1 2>/dev/null); echo \"AGAIN:$c\"\n\
             hook '{plan}' PreToolUse\n\
             while [ ! -f '{go1}' ]; do sleep 0.1; done\n\
             hook '{ask_two}' PreToolUse\n\
             sleep 30\n",
            go0 = go(0).display(),
            go1 = go(1).display(),
            ask = ask.display(),
            plan = plan.display(),
            ask_two = ask_two.display(),
        ),
    )
    .unwrap();
    make_executable(&script);
    let mut daemon = env.spawn_daemon_with(
        script.to_str().unwrap(),
        &[
            (env::SLACK_API_URL, &slack.base_url),
            (env::SLACK_TOKENS, FAKE_TOKENS),
            (env::AWAY_POLL_MS, "0"),
            (env::PHONE_ANSWER_CHECK_MS, "1500"),
        ],
    );

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    tokio::time::timeout(SLOW_TIMEOUT, slack.connected.notified())
        .await
        .expect("the daemon never opened Socket Mode");
    write_frame(
        &mut c,
        &ClientRequest::SetAway {
            on: true,
            keep_awake: true,
        },
    )
    .await
    .unwrap();
    read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::AwayChanged { away: true, .. }))
    })
    .await;
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "pick a colour", 2).await;
    write_frame(
        &mut c,
        &ClientRequest::Attach {
            session: SessionRef::Agent(agent_id.clone()),
            from_seq: None,
            cols: 120,
            rows: 30,
        },
    )
    .await
    .unwrap();
    let dm = |envelope: &str, text: &str, ts: &str, thread: Option<&str>| {
        let mut event = serde_json::json!({
            "type": "message", "channel": "DPHONE", "channel_type": "im",
            "user": "UME", "text": text, "ts": ts,
        });
        if let Some(thread) = thread {
            event["thread_ts"] = thread.into();
        }
        serde_json::json!({
            "envelope_id": envelope,
            "type": "events_api",
            "payload": {"type": "event_callback", "event_id": envelope, "event": event}
        })
    };
    let press = |envelope: &str, ts: &str, action: &str| {
        serde_json::json!({
            "envelope_id": envelope,
            "type": "interactive",
            "payload": {
                "type": "block_actions",
                "user": {"id": "UME"},
                "container": {"type": "message", "message_ts": ts, "channel_id": "DPHONE"},
                "actions": [{"action_id": action, "value": "x"}]
            }
        })
    };
    let didnt_take =
        "⚠ That didn't take: it's still waiting on this. Try again, or answer at your desk.";

    // ---- a plain DM with nothing waiting ----
    slack.send(dm("env-0", "anything?", "1990.000100", None));
    slack
        .wait_for("nothing is waiting", |calls| {
            calls
                .iter()
                .any(|(m, b)| m == "chat.postMessage" && b["text"] == "Nothing is waiting for you.")
        })
        .await;
    std::fs::write(go(0), "").unwrap();

    // ---- a press that doesn't take gets its buttons back ----
    slack
        .wait_for("the question's message", |_| slack.cards().len() == 1)
        .await;
    let (first_ts, _) = slack.cards()[0].clone();
    slack.send(press("env-1", &first_ts, "orion_option_1"));
    let mut seen = Vec::new();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        seen = collected_output(evs);
        String::from_utf8_lossy(&seen).contains("PICKED:2")
    })
    .await;
    slack
        .wait_for("that didn't take", |_| {
            slack.updates(&first_ts) == ["✓ Sent: Green · working again", didnt_take]
        })
        .await;
    let again = slack.updated_blocks(&first_ts).pop().unwrap();
    let texts = block_texts(&again);
    assert_eq!(
        texts[texts.len() - 4..],
        [
            "*Which color do you like?*".to_string(),
            format!("*{didnt_take}*"),
            "[Red|Green|Type an answer…]".to_string(),
            "or reply in this thread".to_string(),
        ]
    );
    // Open again: a second press goes in.
    slack.send(press("env-2", &first_ts, "orion_option_0"));
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        seen = collected_output(evs);
        String::from_utf8_lossy(&seen).contains("AGAIN:1")
    })
    .await;

    // ---- a plan while still red: a message of its own ----
    slack
        .wait_for("the plan's message", |_| slack.cards().len() == 2)
        .await;
    let (plan_ts, plan_card) = slack.cards()[1].clone();
    let plan_texts = block_texts(&plan_card["blocks"]);
    assert_eq!(
        plan_texts[plan_texts.len() - 4..],
        [
            "1. Back up\n2. Migrate",
            orion_daemon::phone::NO_GLANCE,
            "*Approve this plan?*",
            "[Approve|Suggest changes…]"
        ]
    );
    assert_eq!(
        slack.updates(&first_ts)[2],
        "✓ Sent: Red · working again",
        "the second press went in"
    );

    // ---- a question while red over the plan moves the plan's message on ----
    std::fs::write(go(1), "").unwrap();
    slack
        .wait_for("the two questions' message", |_| slack.cards().len() == 3)
        .await;
    let (ask_ts, ask_card) = slack.cards()[2].clone();
    assert_eq!(
        slack.updates(&plan_ts),
        ["Moved on: a newer question is below"]
    );
    let moved = block_texts(&slack.updated_blocks(&plan_ts)[0]);
    assert_eq!(
        moved.last().unwrap(),
        "↓ Moved on: a newer question is below"
    );
    assert!(moved.iter().all(|t| !t.starts_with('[')), "{moved:?}");

    // ---- a plain DM posts it again at the foot ----
    slack.send(dm("env-3", "where was I?", "1991.000100", None));
    slack
        .wait_for("the re-sent message", |_| slack.cards().len() == 4)
        .await;
    let (resent_ts, resent_card) = slack.cards()[3].clone();
    assert_eq!(slack.updates(&ask_ts), ["Re-sent below"]);
    assert_eq!(
        block_texts(&resent_card["blocks"])[1..],
        block_texts(&ask_card["blocks"])[1..]
    );
    // ...and a reply in its thread answers it.
    slack.send(dm("env-4", "purple", "1992.000100", Some(&resent_ts)));
    slack
        .wait_for("✓ Sent on the re-sent message", |_| {
            slack.updates(&resent_ts).first().map(String::as_str)
                == Some("✓ Sent: purple · working again")
        })
        .await;
    assert!(
        !String::from_utf8_lossy(&seen).contains("where was I"),
        "a plain DM types nothing into the session"
    );
    // The press that went in was never called lost: the plan came next.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        slack.updates(&first_ts).len(),
        3,
        "{:?}",
        slack.updates(&first_ts)
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// THE PHONE BRIDGE catching up, against a fake Slack. A session that
/// asks while you are at the desk posts nothing; going away by hand posts
/// it once however often the away reading looks; coming back and going
/// away again with it still unanswered posts it again at the foot, the old
/// copy `Re-sent below`.
#[tokio::test]
async fn a_session_already_waiting_reaches_the_phone_as_you_go_away() {
    use orion_core::AgentStatus;
    let slack = FakeSlack::start().await;
    let env = TestEnv::new();
    let repo = env.make_repo();
    env.write_config(r#"{"away": {"quiet": null}}"#);
    let transcript = env.tmp.path().join("transcript.jsonl");
    std::fs::write(
        &transcript,
        serde_json::json!({"type": "assistant", "message": {"id": "m1", "role": "assistant",
            "content": [{"type": "text", "text": "Looking."}]}})
        .to_string()
            + "\n",
    )
    .unwrap();
    let ask = env.tmp.path().join("ask.json");
    std::fs::write(
        &ask,
        serde_json::json!({
            "session_id": "sess-1",
            "hook_event_name": "PreToolUse",
            "transcript_path": transcript,
            "tool_name": "AskUserQuestion",
            "tool_input": {"questions": [{"question": "Which color do you like?",
                "multiSelect": false, "options": [{"label": "Red"}, {"label": "Green"}]}]}
        })
        .to_string(),
    )
    .unwrap();
    let script = env.tmp.path().join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             curl -sS -m 3 -X POST -H \"Authorization: Bearer $ORION_API_TOKEN\" \
             -H 'Content-Type: application/json' --data-binary @'{ask}' \
             \"$ORION_API_URL/api/hooks/claude?agentId=$ORION_AGENT_ID&hookEvent=PreToolUse\" >/dev/null\n\
             sleep 30\n",
            ask = ask.display(),
        ),
    )
    .unwrap();
    make_executable(&script);
    let mut daemon = env.spawn_daemon_with(
        script.to_str().unwrap(),
        &[
            (env::SLACK_API_URL, &slack.base_url),
            (env::SLACK_TOKENS, FAKE_TOKENS),
            (env::AWAY_POLL_MS, "0"),
        ],
    );

    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    tokio::time::timeout(SLOW_TIMEOUT, slack.connected.notified())
        .await
        .expect("the daemon never opened Socket Mode");
    let agent_id = create_agent_get_id(&mut c, &worktree.id, "pick a colour", 2).await;
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        status_change_at(evs, &agent_id, AgentStatus::NeedsFeedback).is_some()
    })
    .await;
    // At the desk: nothing goes.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(slack.cards().is_empty(), "{:#?}", slack.chats());

    let set_away = |on: bool| ClientRequest::SetAway {
        on,
        keep_awake: false,
    };
    write_frame(&mut c, &set_away(true)).await.unwrap();
    slack
        .wait_for("the waiting session's message", |_| {
            slack.cards().len() == 1
        })
        .await;
    let (_, blocks) = slack.cards()[0].clone();
    assert!(
        block_texts(&blocks["blocks"])
            .iter()
            .any(|t| t.contains("Which color do you like?")),
        "{blocks:#?}"
    );

    let (first_ts, _) = slack.cards()[0].clone();
    // Still away: a second look posts nothing more.
    write_frame(&mut c, &set_away(true)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(slack.cards().len(), 1, "{:#?}", slack.chats());

    write_frame(&mut c, &set_away(false)).await.unwrap();
    write_frame(&mut c, &set_away(true)).await.unwrap();
    slack
        .wait_for("the waiting session's message again", |_| {
            slack.cards().len() == 2
        })
        .await;
    assert_eq!(slack.updates(&first_ts), ["Re-sent below"]);
    let (_, again) = slack.cards()[1].clone();
    assert!(
        block_texts(&again["blocks"])
            .iter()
            .any(|t| t.contains("Which color do you like?")),
        "{again:#?}"
    );

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}

/// The live agent rows, off a Snapshot on a connection of their own.
async fn agents_now(sock: &Path) -> Vec<orion_core::Agent> {
    let mut c = connect(sock).await;
    handshake(&mut c).await;
    write_frame(&mut c, &ClientRequest::Subscribe)
        .await
        .unwrap();
    let events = read_events_until(&mut c, EVENT_TIMEOUT, |evs| {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::Snapshot { .. }))
    })
    .await;
    events
        .into_iter()
        .find_map(|e| match e {
            ServerEvent::Snapshot { agents, .. } => Some(agents),
            _ => None,
        })
        .unwrap()
}

/// **Factory account** changed: the factory's sessions move to the new
/// account through the planner the app runs on every tick
/// (`automations::account::plan`). A session at rest goes at once — its
/// transcript copied to the same place under the new account's config dir,
/// the row on the new account, and `claude --resume` of the same session
/// relaunched with that dir as its `CLAUDE_CONFIG_DIR` — while one
/// mid-turn waits, nothing of it copied and its turn left running, and
/// goes the same way once its turn is over. A scripted `claude`, no real
/// one.
#[tokio::test]
async fn the_factory_moves_its_sessions_to_the_new_account_each_as_its_turn_ends() {
    use orion_core::AgentStatus;
    use orion_tui::automations::account::plan;
    let env = TestEnv::new();
    let repo = env.make_repo();
    let dir = env.tmp.path().to_path_buf();
    let account_a = dir.join("claude-a");
    let account_b = dir.join("claude-b");
    env.write_config(
        &serde_json::json!({
            "claude_accounts": [{"id": "claude-b", "config_dir": account_b.to_str().unwrap()}]
        })
        .to_string(),
    );
    // The rc file's `claude`: each run records its config dir and argv,
    // and the env its hooks would post with, then waits like a CLI.
    let rc = dir.join("rc.sh");
    std::fs::write(
        &rc,
        format!(
            concat!(
                "claude() {{\n",
                "  args=$(printf '%s ' \"$@\" | tr '\\n' ' ')\n",
                "  echo \"CFG=$CLAUDE_CONFIG_DIR ARGS=$args\" >> '{d}/runs-'\"$ORION_AGENT_ID\"\n",
                "  env > '{d}/env-'\"$ORION_AGENT_ID\"\n",
                "  exec sleep 600\n",
                "}}\n",
            ),
            d = dir.display()
        ),
    )
    .unwrap();
    let shell = dir.join("factory-shell.sh");
    std::fs::write(
        &shell,
        format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\nexport PATH\nexec /bin/bash -c \". '{}'; $4\"\n",
            rc.display()
        ),
    )
    .unwrap();
    make_executable(&shell);
    let daemon_env = [(env::CLAUDE_CONFIG_DIR, account_a.to_str().unwrap())];
    let mut daemon = env.spawn_daemon_in(&shell, None, &daemon_env);
    let mut c = connect(&env.sock()).await;
    handshake(&mut c).await;
    let worktree = add_project_get_main_worktree(&mut c, &repo).await;
    let mut ids = Vec::new();
    for (req_id, name) in [(2, "busy"), (3, "idle")] {
        write_frame(
            &mut c,
            &ClientRequest::CreateAgent {
                mode: Default::default(),
                req_id,
                worktree: worktree.id.clone(),
                name: name.into(),
                kind: AgentKind::Claude,
                custom_harness: None,
                model: None,
                effort: None,
                auto_title: false,
                starting_prompt: None,
                automation: Some("bug_fixer".into()),
            },
        )
        .await
        .unwrap();
        let events =
            read_events_until(&mut c, EVENT_TIMEOUT, |evs| find_ack(evs, req_id).is_some()).await;
        let Some(ServerEvent::Ack {
            created: Some(EntityId::Agent(id)),
            ..
        }) = find_ack(&events, req_id)
        else {
            panic!("CreateAgent failed: {events:#?}");
        };
        ids.push(id.clone());
    }
    let (busy, idle) = (ids[0].clone(), ids[1].clone());
    let runs = |id: &orion_core::AgentId| -> Vec<String> {
        std::fs::read_to_string(dir.join(format!("runs-{}", id.as_str())))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    let wait_runs = |id: orion_core::AgentId, n: usize| {
        let path = dir.join(format!("runs-{}", id.as_str()));
        async move {
            let deadline = tokio::time::Instant::now() + SPAWN_CHAIN_TIMEOUT;
            while std::fs::read_to_string(&path)
                .map(|s| s.lines().count())
                .unwrap_or(0)
                < n
            {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{path:?} never had {n} runs"
                );
                tokio::time::sleep(POLL_STEP).await;
            }
        }
    };
    wait_runs(busy.clone(), 1).await;
    wait_runs(idle.clone(), 1).await;

    // A turn on each, its transcript under the first account; the idle
    // one's turn ends.
    let hooks = read_env_file(&dir.join(format!("env-{}", busy.as_str()))).await;
    let port: u16 = hooks[env::API_URL]
        .rsplit(':')
        .next()
        .unwrap()
        .trim_end_matches('/')
        .parse()
        .unwrap();
    let token = hooks[env::API_TOKEN].clone();
    let hook = |id: &orion_core::AgentId, event: &str, body: String| {
        let path = format!(
            "/api/hooks/claude?agentId={}&hookEvent={event}",
            id.as_str()
        );
        let token = token.clone();
        async move {
            let (status, _) = hook_post_json(port, &path, &token, &body).await;
            assert_eq!(status, 200);
        }
    };
    let slug = account_a.join("projects").join("-repo");
    std::fs::create_dir_all(slug.join("sid-idle").join("subagents")).unwrap();
    for (id, sid) in [(&busy, "sid-busy"), (&idle, "sid-idle")] {
        std::fs::write(slug.join(format!("{sid}.jsonl")), "{\"type\":\"user\"}\n").unwrap();
        hook(
            id,
            "UserPromptSubmit",
            format!(r#"{{"session_id":"{sid}","prompt":"go"}}"#),
        )
        .await;
    }
    std::fs::write(
        slug.join("sid-idle/subagents/agent-1.jsonl"),
        "{\"type\":\"assistant\"}\n",
    )
    .unwrap();
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        status_change_at(evs, &busy, AgentStatus::Running).is_some()
            && status_change_at(evs, &idle, AgentStatus::Running).is_some()
    })
    .await;
    hook(&idle, "Stop", r#"{"session_id":"sid-idle"}"#.into()).await;
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        status_change_at(evs, &idle, AgentStatus::Finished).is_some()
    })
    .await;

    // The first look: the idle session goes, the busy one waits.
    let waiting = vec![busy.clone(), idle.clone()];
    let (send, waiting) = plan(&agents_now(&env.sock()).await, &waiting, "claude-b");
    assert_eq!(send, std::slice::from_ref(&idle));
    assert_eq!(waiting, std::slice::from_ref(&busy));
    let moved_slug = account_b.join("projects").join("-repo");
    let mut req_id = 10;
    let mut carry = |id: orion_core::AgentId| {
        req_id += 1;
        (
            req_id,
            ClientRequest::ContinueAgentOn {
                req_id,
                id,
                harness: "claude-b".into(),
                then: None,
            },
        )
    };
    let (req, frame) = carry(idle.clone());
    write_frame(&mut c, &frame).await.unwrap();
    let events = read_events_until(&mut c, SPAWN_CHAIN_TIMEOUT, |evs| {
        matches!(find_ack(evs, req), Some(ServerEvent::Error { .. }))
            || (find_ack(evs, req).is_some()
                && upserted_agent(evs, &idle)
                    .is_some_and(|a| a.custom_harness.as_deref() == Some("claude-b")))
    })
    .await;
    assert!(
        matches!(find_ack(&events, req), Some(ServerEvent::Ack { .. })),
        "{events:#?}"
    );
    assert_eq!(
        std::fs::read_to_string(moved_slug.join("sid-idle.jsonl")).unwrap(),
        "{\"type\":\"user\"}\n"
    );
    assert!(moved_slug
        .join("sid-idle/subagents/agent-1.jsonl")
        .is_file());
    assert!(
        !moved_slug.join("sid-busy.jsonl").exists(),
        "the session mid-turn is not touched"
    );
    wait_runs(idle.clone(), 2).await;
    let again = &runs(&idle)[1];
    assert!(
        again.starts_with(&format!("CFG={} ", account_b.display()))
            && again.contains("--resume sid-idle"),
        "{again}"
    );
    assert_eq!(runs(&busy).len(), 1, "its turn runs on");

    // Still mid-turn: the next look waits again. Its turn over, it goes.
    let (send, still) = plan(&agents_now(&env.sock()).await, &waiting, "claude-b");
    assert!(send.is_empty());
    assert_eq!(still, std::slice::from_ref(&busy));
    hook(&busy, "Stop", r#"{"session_id":"sid-busy"}"#.into()).await;
    read_events_until(&mut c, SLOW_TIMEOUT, |evs| {
        status_change_at(evs, &busy, AgentStatus::Finished).is_some()
    })
    .await;
    let (send, still) = plan(&agents_now(&env.sock()).await, &waiting, "claude-b");
    assert_eq!(send, std::slice::from_ref(&busy));
    assert!(still.is_empty());
    let (req, frame) = carry(busy.clone());
    write_frame(&mut c, &frame).await.unwrap();
    let events = read_events_until(&mut c, SPAWN_CHAIN_TIMEOUT, |evs| {
        matches!(find_ack(evs, req), Some(ServerEvent::Error { .. }))
            || (find_ack(evs, req).is_some()
                && upserted_agent(evs, &busy)
                    .is_some_and(|a| a.custom_harness.as_deref() == Some("claude-b")))
    })
    .await;
    assert!(
        matches!(find_ack(&events, req), Some(ServerEvent::Ack { .. })),
        "{events:#?}"
    );
    wait_runs(busy.clone(), 2).await;
    let again = &runs(&busy)[1];
    assert!(
        again.starts_with(&format!("CFG={} ", account_b.display()))
            && again.contains("--resume sid-busy"),
        "{again}"
    );
    let rows = agents_now(&env.sock()).await;
    for id in [&busy, &idle] {
        let row = rows.iter().find(|a| &a.id == id).unwrap();
        assert_eq!(row.custom_harness.as_deref(), Some("claude-b"));
        assert!(row.session_id.is_some());
    }
    let (send, still) = plan(&rows, &[busy.clone(), idle.clone()], "claude-b");
    assert!(send.is_empty() && still.is_empty(), "both there: done");

    write_frame(&mut c, &ClientRequest::Shutdown).await.unwrap();
    wait_for_exit(&mut daemon);
}
