//! Unix-socket server: accept loop and per-client request handling. The
//! PTY plane of a connection (attach replay, forwarding) lives in `attach`.

use crate::attach::{self, PaneSize};
use crate::pr_scope::CreatePrAgentSpec;
use crate::registry::{CreateAgentSpec, Daemon};
use anyhow::Result;
use orion_core::codec::{read_frame_or_undecodable, write_frame, Frame};
use orion_core::{
    ClientRequest, ServerEvent, SessionRef, PROTOCOL_VERSION, UNDECODABLE_FRAME_HINT,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

pub async fn accept_loop(daemon: Arc<Daemon>, listener: UnixListener) {
    loop {
        tokio::select! {
            _ = daemon.shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let daemon = daemon.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_client(daemon, stream).await {
                            tracing::debug!(error = %e, "client connection ended with error");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            },
        }
    }
}

async fn handle_client(daemon: Arc<Daemon>, stream: UnixStream) -> Result<()> {
    let (read_half, write_half) = stream.into_split();
    let mut reader = tokio::io::BufReader::new(read_half);

    // Single writer task; everything else sends frames through this channel
    // so PTY forwards and RPC replies never interleave mid-frame.
    let (out_tx, mut out_rx) = mpsc::channel::<ServerEvent>(256);
    let writer_task = tokio::spawn(async move {
        let mut w = BufWriter::new(write_half);
        while let Some(ev) = out_rx.recv().await {
            if write_frame(&mut w, &ev).await.is_err() {
                break;
            }
        }
        let _ = w.shutdown().await;
    });

    // Per-connection attach state: forward-task handles keyed by session.
    let mut attached: HashMap<SessionRef, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut handshaken = false;

    let result: Result<()> = async {
        while let Some(frame) = read_frame_or_undecodable::<ClientRequest, _>(&mut reader).await? {
            let req = match frame {
                Frame::Msg(req) => req,
                // A request from a client built off other protocol types —
                // the handshake compares only PROTOCOL_VERSION. Refuse that
                // one request, so the intent waiting on it fails where the
                // user can see it (a QUICK PROMPT comes back with its text),
                // and keep serving: ending the connection here left the TUI
                // talking to nothing, every launch's prompt lost with it.
                // Before the handshake there is nothing to keep, and the
                // leading integer of a `Hello` is no req_id.
                Frame::Undecodable { error, req_id } => {
                    tracing::warn!(
                        req_id,
                        error = %error,
                        handshaken,
                        "a request did not decode; the client is likely another build"
                    );
                    let _ = out_tx
                        .send(ServerEvent::Error {
                            req_id: req_id.filter(|_| handshaken),
                            message: UNDECODABLE_FRAME_HINT.into(),
                        })
                        .await;
                    if !handshaken {
                        break;
                    }
                    continue;
                }
            };
            match req {
                ClientRequest::Hello { protocol_version } => {
                    handshaken = protocol_version == PROTOCOL_VERSION;
                    let reply = if handshaken {
                        ServerEvent::HelloOk {
                            protocol_version: PROTOCOL_VERSION,
                            daemon_pid: std::process::id(),
                        }
                    } else {
                        ServerEvent::Incompatible {
                            daemon_protocol_version: PROTOCOL_VERSION,
                        }
                    };
                    let closing = !handshaken;
                    let _ = out_tx.send(reply).await;
                    if closing {
                        break;
                    }
                }
                _ if !handshaken => {
                    let _ = out_tx
                        .send(ServerEvent::Error {
                            req_id: None,
                            message: "handshake required".into(),
                        })
                        .await;
                    break;
                }
                ClientRequest::Subscribe => {
                    let snapshot = daemon.snapshot().unwrap_or(ServerEvent::Snapshot {
                        projects: vec![],
                        worktrees: vec![],
                        agents: vec![],
                        terminals: vec![],
                        links: vec![],
                        pr_seen: vec![],
                        ui_state: None,
                    });
                    let _ = out_tx.send(snapshot).await;
                    let _ = out_tx.send(daemon.stacks.current()).await;
                    let _ = out_tx.send(daemon.away.current()).await;
                    let _ = out_tx.send(daemon.slack.current()).await;
                    let _ = out_tx.send(daemon.visits_current()).await;
                    let notes = std::mem::take(&mut *daemon.boot_notes.lock().unwrap());
                    for message in notes {
                        let _ = out_tx
                            .send(ServerEvent::Error {
                                req_id: None,
                                message,
                            })
                            .await;
                    }
                    let mut rx = daemon.events.subscribe();
                    // STACK STATUS sleeps while nobody is subscribed: a
                    // client arriving gets the last statuses at once, and
                    // fresh ones right after; it counts as watching until
                    // it goes.
                    let watching = daemon.stacks.watching();
                    let tx = out_tx.clone();
                    tokio::spawn(async move {
                        let _watching = watching;
                        loop {
                            // A client gone drops its subscription at once,
                            // not on the next event, so the poll can tell.
                            let ev = tokio::select! {
                                _ = tx.closed() => break,
                                ev = rx.recv() => ev,
                            };
                            match ev {
                                Ok(ev) => {
                                    if tx.send(ev).await.is_err() {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    continue
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    });
                }
                ClientRequest::Attach {
                    session: sref,
                    from_seq,
                    cols,
                    rows,
                } => {
                    match daemon.ensure_session(&sref, cols, rows) {
                        Ok(session) => {
                            // Replay inline, before the loop takes the next
                            // request, so the Scrollback precedes any later
                            // reply; the forward task follows from there.
                            let size = PaneSize { cols, rows };
                            let (events_rx, replay_end) =
                                attach::bind(&session, &sref, &out_tx, size, from_seq).await;
                            // A SETUP TERMINAL that failed replays how it
                            // ended. Say it is over, or the
                            // pane would offer to type into a process that
                            // is gone.
                            if let Some(exit_code) = daemon.finished_run_exit(&sref) {
                                let _ = out_tx
                                    .send(ServerEvent::SessionExited {
                                        session: sref.clone(),
                                        exit_code,
                                    })
                                    .await;
                            }

                            let rebind = attached.remove(&sref);
                            if let Some(old) = &rebind {
                                old.abort();
                            }
                            let handle = tokio::spawn(attach::forward(
                                daemon.clone(),
                                session,
                                sref.clone(),
                                events_rx,
                                out_tx.clone(),
                                replay_end,
                                size,
                            ));
                            // Count this connection once even across
                            // re-attaches to the same session.
                            if rebind.is_none() {
                                daemon.note_attached(&sref);
                            }
                            attached.insert(sref, handle);
                        }
                        Err(e) => {
                            let _ = out_tx
                                .send(ServerEvent::Error {
                                    req_id: None,
                                    message: format!("attach: {e:#}"),
                                })
                                .await;
                        }
                    }
                }
                ClientRequest::Detach { session } => {
                    if let Some(h) = attached.remove(&session) {
                        h.abort();
                        daemon.note_detached(&session);
                    }
                }
                ClientRequest::Input { session, data } => {
                    if let Some(s) = daemon.session(&session) {
                        if let Err(e) = s.write_input(&data) {
                            tracing::warn!(error = %e, "pty write failed");
                        }
                    }
                }
                ClientRequest::Resize {
                    session,
                    cols,
                    rows,
                } => {
                    if let Some(s) = daemon.session(&session) {
                        let _ = s.resize(cols, rows);
                    }
                }
                ClientRequest::Shutdown => {
                    tracing::info!("shutdown requested by client");
                    daemon.shutdown.cancel();
                    break;
                }
                ClientRequest::SaveUiState { json } => {
                    let _ = daemon.store.save_ui_state(&json);
                }
                ClientRequest::MarkPrSeen { url, marker } => {
                    let _ = daemon.store.mark_pr_seen(&url, &marker);
                }
                ClientRequest::MarkAgentSeen { id } => {
                    if let Err(e) = daemon.mark_agent_seen(&id) {
                        tracing::warn!(error = %e, "mark agent seen failed");
                    }
                }
                ClientRequest::SetAway { on, keep_awake } => {
                    daemon.set_away_by_hand(on, keep_awake)
                }
                ClientRequest::SlackReconnect => daemon.slack.reconnect(),
                ClientRequest::SlackBacklog { since } => {
                    let (daemon, out_tx) = (daemon.clone(), out_tx.clone());
                    tokio::spawn(async move {
                        let kept = {
                            let daemon = daemon.clone();
                            tokio::task::spawn_blocking(move || {
                                daemon.store.slack_messages_since(since.as_deref())
                            })
                            .await
                        };
                        let kept = match kept {
                            Ok(Ok(kept)) => kept,
                            Ok(Err(e)) => {
                                tracing::warn!(error = %e, "slack backlog not read");
                                return;
                            }
                            Err(_) => return,
                        };
                        for event in kept {
                            if let Some(event) = crate::slack::inbox_event(&event) {
                                if out_tx.send(event).await.is_err() {
                                    return;
                                }
                            }
                        }
                    });
                }
                ClientRequest::PostFactoryCard { card } => daemon.factory_post(card),
                ClientRequest::UpdateFactoryCard { key, card } => daemon.factory_update(key, card),
                ClientRequest::GetMetrics { req_id } => {
                    // A machine-wide process-table walk takes a few ms; keep
                    // it off the request loop so Input/Attach frames keep
                    // flowing.
                    let pids = daemon.session_pids();
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let snapshot =
                            tokio::task::spawn_blocking(move || crate::metrics::collect(pids))
                                .await;
                        if let Ok(snapshot) = snapshot {
                            let _ = out_tx.send(ServerEvent::Metrics { req_id, snapshot }).await;
                        }
                    });
                }
                // ---- entity CRUD: run the op, reply Ack/Error ----
                ClientRequest::AddProject {
                    req_id,
                    path,
                    name,
                    create_missing,
                } => {
                    reply(
                        &out_tx,
                        req_id,
                        daemon
                            .add_project(&path, name, create_missing)
                            .await
                            .map(Some),
                    )
                    .await;
                }
                ClientRequest::RemoveProject { req_id, id } => {
                    reply_done(&out_tx, req_id, daemon.remove_project(&id)).await;
                }
                ClientRequest::RenameProject { req_id, id, name } => {
                    reply(
                        &out_tx,
                        req_id,
                        daemon.rename_project(&id, &name).map(|_| None),
                    )
                    .await;
                }
                ClientRequest::CreateWorktree {
                    req_id,
                    project,
                    branch,
                    base,
                    existing,
                    launch,
                } => {
                    // A create fetches `origin` and then runs the WORKTREE
                    // HOOK, each bounded by a 30 s timeout; off the request
                    // loop, like the delete below, so Input/Attach frames on
                    // this connection never wait on either.
                    let daemon = daemon.clone();
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let created = match launch.filter(|_| base.is_none() && !existing) {
                            Some(launch) => {
                                daemon
                                    .create_launch_worktree(&project, &branch, &launch)
                                    .await
                            }
                            None => {
                                daemon
                                    .create_worktree(&project, &branch, base.as_deref(), existing)
                                    .await
                            }
                        };
                        reply(&out_tx, req_id, created.map(Some)).await;
                    });
                }
                ClientRequest::DeleteWorktree { req_id, id, force } => {
                    // `git worktree remove` can take seconds on a large
                    // checkout; run it off the request loop so Input/Attach
                    // frames keep flowing while it grinds. `worktree_ops`
                    // still serializes it against create/sync.
                    let daemon = daemon.clone();
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        match daemon.delete_worktree(&id, force).await {
                            Ok(crate::registry::WorktreeDelete::HasChanges(files)) => {
                                let _ = out_tx
                                    .send(ServerEvent::WorktreeHasChanges { req_id, id, files })
                                    .await;
                            }
                            result => reply_done(&out_tx, req_id, result.map(|_| ())).await,
                        }
                    });
                }
                ClientRequest::CreateAgent {
                    req_id,
                    worktree,
                    name,
                    kind,
                    custom_harness,
                    model,
                    effort,
                    auto_title,
                    starting_prompt,
                    mode,
                    automation,
                } => {
                    // Logged by mode only — never the prompt text.
                    let launch_mode = starting_prompt.as_ref().map(|_| "preset");
                    let result = daemon
                        .create_agent(CreateAgentSpec {
                            worktree: worktree.clone(),
                            name,
                            kind,
                            custom_harness,
                            model,
                            effort,
                            auto_title,
                            starting_prompt,
                            pr_url: None,
                            mode,
                            automation,
                        })
                        .await;
                    if let Some(launch_mode) = launch_mode {
                        match &result {
                            Ok(orion_core::EntityId::Agent(agent)) => tracing::info!(
                                req_id,
                                agent = %agent,
                                kind = kind.as_str(),
                                worktree = %worktree,
                                launch_mode,
                                "agent session spawned"
                            ),
                            Err(error) => tracing::warn!(
                                req_id,
                                error = %error,
                                kind = kind.as_str(),
                                worktree = %worktree,
                                launch_mode,
                                "agent session spawn failed"
                            ),
                            Ok(_) => unreachable!("CreateAgent returned a non-agent id"),
                        }
                    }
                    reply(&out_tx, req_id, result.map(Some)).await;
                }
                ClientRequest::CreatePrAgent {
                    req_id,
                    project,
                    name,
                    kind,
                    custom_harness,
                    model,
                    effort,
                    auto_title,
                    pr_url,
                    head,
                    starting_prompt,
                    mode,
                    automation,
                } => {
                    // A PR SESSION whose checkout does not exist yet is a
                    // fetch and a `git worktree add` before the CLI spawns
                    // — seconds, each step bounded by its own timeout. Off
                    // the request loop, like `CreateWorktree` above: the
                    // client put stand-in rows up precisely so the user
                    // keeps working meanwhile, and run inline every
                    // Attach, Input and Resize on this connection queued
                    // behind it — moving to another session showed nothing
                    // until the Ack. `worktree_ops` still serializes the
                    // checkout against every other worktree op.
                    let daemon = daemon.clone();
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let result = daemon
                            .create_pr_agent(CreatePrAgentSpec {
                                project: project.clone(),
                                name,
                                kind,
                                custom_harness,
                                model,
                                effort,
                                auto_title,
                                pr_url: pr_url.clone(),
                                head,
                                starting_prompt,
                                mode,
                                automation,
                            })
                            .await;
                        match &result {
                            Ok(orion_core::EntityId::Agent(agent)) => tracing::info!(
                                req_id,
                                agent = %agent,
                                kind = kind.as_str(),
                                project = %project,
                                pr_url = %pr_url,
                                launch_mode = "pull_request",
                                "agent session spawned"
                            ),
                            Err(error) => tracing::warn!(
                                req_id,
                                error = %error,
                                kind = kind.as_str(),
                                project = %project,
                                pr_url = %pr_url,
                                launch_mode = "pull_request",
                                "agent session spawn failed"
                            ),
                            Ok(_) => unreachable!("CreatePrAgent returned a non-agent id"),
                        }
                        reply(&out_tx, req_id, result.map(Some)).await;
                    });
                }
                ClientRequest::CreatePrWorktree {
                    req_id,
                    project,
                    pr_url,
                    head,
                } => {
                    // A fetch and a `git worktree add`, off the request
                    // loop as `CreatePrAgent`'s checkout is.
                    let daemon = daemon.clone();
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let result = daemon.create_pr_worktree(&project, &pr_url, &head).await;
                        reply(&out_tx, req_id, result.map(Some)).await;
                    });
                }
                ClientRequest::PrewarmWorktreeSessions {
                    worktree,
                    cols,
                    rows,
                } => {
                    // Returns at once: the sweep boots the worktree's dead
                    // sessions on its own task, staggered, skipping the one
                    // the Attach above already spawned. Racing that Attach is
                    // safe — ensure_session's spawn gate makes the
                    // check-and-spawn atomic, so neither can double-fork.
                    daemon.prewarm_worktree_sessions(&worktree, cols, rows);
                }
                ClientRequest::RenameAgent { req_id, id, name } => {
                    reply_done(&out_tx, req_id, daemon.rename_agent(&id, &name)).await;
                }
                ClientRequest::AutoRenameAgent { req_id, id, name } => {
                    reply_done(&out_tx, req_id, daemon.auto_rename_agent(&id, &name)).await;
                }
                ClientRequest::SpawnSiblingAgent {
                    req_id,
                    id,
                    kind,
                    starting_prompt,
                    worktree,
                    base,
                    project,
                    harness,
                    model,
                    effort,
                } => {
                    // Logged by mode only — never the prompt text.
                    let result = daemon
                        .spawn_sibling_agent(
                            &id,
                            crate::sibling::Launch {
                                kind,
                                harness,
                                model,
                                effort,
                            },
                            &starting_prompt,
                            worktree.as_deref(),
                            base.as_deref(),
                            project.as_deref(),
                        )
                        .await;
                    match &result {
                        Ok(orion_core::EntityId::Agent(agent)) => tracing::info!(
                            req_id,
                            agent = %agent,
                            spawned_by = %id,
                            launch_mode = "sibling",
                            "agent session spawned"
                        ),
                        Err(error) => tracing::warn!(
                            req_id,
                            error = %error,
                            spawned_by = %id,
                            launch_mode = "sibling",
                            "agent session spawn failed"
                        ),
                        Ok(_) => unreachable!("SpawnSiblingAgent returned a non-agent id"),
                    }
                    reply(&out_tx, req_id, result.map(Some)).await;
                }
                ClientRequest::OpenFiles {
                    req_id,
                    id,
                    paths,
                    lines,
                } => {
                    reply_done(&out_tx, req_id, daemon.open_files(&id, paths, lines)).await;
                }
                ClientRequest::AgentRun { req_id, id, action } => {
                    match daemon.agent_run(&id, &action) {
                        Ok(Some(status)) => {
                            let _ = out_tx
                                .send(ServerEvent::StackStatusReply { req_id, status })
                                .await;
                        }
                        result => reply_done(&out_tx, req_id, result.map(drop)).await,
                    }
                }
                ClientRequest::EnterWorktree {
                    req_id,
                    id,
                    branch,
                    base,
                    project,
                } => {
                    let ev = match daemon
                        .enter_worktree(&id, &branch, base.as_deref(), project.as_deref())
                        .await
                    {
                        Ok((worktree, outcome)) => ServerEvent::WorktreeEntered {
                            req_id,
                            worktree,
                            outcome,
                        },
                        Err(e) => ServerEvent::Error {
                            req_id: Some(req_id),
                            message: format!("{e:#}"),
                        },
                    };
                    let _ = out_tx.send(ev).await;
                }
                ClientRequest::ArchiveAgent { req_id, id } => {
                    reply_done(&out_tx, req_id, daemon.archive_agent(&id)).await;
                }
                ClientRequest::UnarchiveAgent { req_id, id } => {
                    reply_done(&out_tx, req_id, daemon.unarchive_agent(&id)).await;
                }
                ClientRequest::DeleteAgent { req_id, id } => {
                    reply_done(&out_tx, req_id, daemon.delete_agent(&id)).await;
                }
                ClientRequest::RestartAgent { req_id, id } => {
                    reply_done(&out_tx, req_id, daemon.restart_agent(&id).await).await;
                }
                // Inline, as Attach boots inline: an Attach the client sends
                // right after finds the session this turn started.
                ClientRequest::SendTurn {
                    req_id,
                    id,
                    text,
                    cols,
                    rows,
                } => {
                    let result = daemon.send_turn(&id, &text, cols, rows);
                    reply_done(&out_tx, req_id, result).await;
                }
                // Off the request loop: the dialog's keystrokes go in a
                // beat apart, and this connection's own typing must not
                // wait on them.
                ClientRequest::Answer { req_id, id, answer } => {
                    let daemon = daemon.clone();
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let result = daemon.answer(&id, answer).await;
                        reply_done(&out_tx, req_id, result).await;
                    });
                }
                // A transcript tail runs to a megabyte: read off the
                // async workers.
                ClientRequest::LastResponse { req_id, id } => {
                    let daemon = daemon.clone();
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let (text, reason) =
                            tokio::task::spawn_blocking(move || daemon.last_response(&id))
                                .await
                                .unwrap_or_default();
                        let _ = out_tx
                            .send(ServerEvent::LastResponse {
                                req_id,
                                text,
                                reason,
                            })
                            .await;
                    });
                }
                ClientRequest::ContinueAgentOn {
                    req_id,
                    id,
                    harness,
                    then,
                } => {
                    // A transcript runs to megabytes and the respawn is a
                    // login shell: off the request loop, and off the async
                    // workers, so this connection's keystrokes never wait
                    // on the copy.
                    let daemon = daemon.clone();
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        let result = tokio::task::spawn_blocking(move || {
                            daemon.continue_agent_on_with(&id, &harness, then.as_deref())
                        })
                        .await
                        .unwrap_or_else(|e| {
                            Err(anyhow::anyhow!("continuing the session failed: {e}"))
                        });
                        reply_done(&out_tx, req_id, result).await;
                    });
                }
                ClientRequest::CreateTerminal {
                    req_id,
                    worktree,
                    name,
                } => {
                    reply(
                        &out_tx,
                        req_id,
                        daemon.create_terminal(&worktree, name).map(Some),
                    )
                    .await;
                }
                ClientRequest::UpdateLink { req_id, id, url } => {
                    reply_done(&out_tx, req_id, daemon.update_link(&id, &url)).await;
                }
                ClientRequest::DeleteLink { req_id, id } => {
                    reply_done(&out_tx, req_id, daemon.delete_link(&id)).await;
                }
                ClientRequest::RenameTerminal { req_id, id, name } => {
                    reply_done(&out_tx, req_id, daemon.rename_terminal(&id, &name)).await;
                }
                ClientRequest::CloseTerminal { req_id, id } => {
                    reply_done(&out_tx, req_id, daemon.close_terminal(&id)).await;
                }
                ClientRequest::StartRun {
                    req_id,
                    worktree,
                    command,
                } => {
                    let started = daemon.start_run(&worktree, command.as_deref());
                    reply(&out_tx, req_id, started.map(Some)).await;
                }
                ClientRequest::StopRun { req_id, worktree } => {
                    reply_done(&out_tx, req_id, daemon.stop_run(&worktree)).await;
                }
                ClientRequest::RestartRun { req_id, worktree } => {
                    reply_done(&out_tx, req_id, daemon.restart_run(&worktree)).await;
                }
            }
        }
        Ok(())
    }
    .await;

    for (sref, h) in attached.drain() {
        h.abort();
        daemon.note_detached(&sref);
    }
    drop(out_tx);
    let _ = writer_task.await;
    result
}

/// [`reply`] for the requests that create nothing: success is a bare Ack.
async fn reply_done(out_tx: &mpsc::Sender<ServerEvent>, req_id: u64, result: anyhow::Result<()>) {
    reply(out_tx, req_id, result.map(|_| None)).await
}

async fn reply(
    out_tx: &mpsc::Sender<ServerEvent>,
    req_id: u64,
    result: anyhow::Result<Option<orion_core::EntityId>>,
) {
    let ev = match result {
        Ok(created) => ServerEvent::Ack { req_id, created },
        Err(e) => ServerEvent::Error {
            req_id: Some(req_id),
            message: format!("{e:#}"),
        },
    };
    let _ = out_tx.send(ev).await;
}
