mod cli;
mod ssh;
mod upgrade;

use anyhow::Result;
use clap::Parser;
use cli::{
    AutofixCommand, Cli, Command, ConfigCommand, FactoryCommand, KnowledgeCommand, PrCommand,
    PrFactsCommand,
};
use std::path::Path;

fn main() -> Result<()> {
    // As Orion.app's own executable this binary is only the launcher: it
    // becomes the app's Ghostty here, before an argument is read.
    orion_tui::app_bundle::run_if_launcher();
    orion_tui::app_bundle::settle_inside();
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Daemon { foreground }) => {
            init_daemon_logging(foreground)?;
            log_fatal(
                orion_daemon::run_daemon(),
                &orion_core::paths::daemon_log_path(),
            )
        }
        Some(Command::Add { path }) => orion_tui::run_add_project(path),
        Some(Command::Config { command }) => orion_tui::run_config(match command {
            ConfigCommand::Path => orion_tui::ConfigOp::Path,
        }),
        Some(Command::Kill) => orion_tui::run_kill(),
        Some(Command::Rename { title, force }) => {
            let mode = if force {
                orion_tui::RenameMode::Force
            } else {
                orion_tui::RenameMode::Auto
            };
            orion_tui::run_rename(title.join(" "), mode)
        }
        Some(Command::Worktree {
            name,
            base,
            project,
        }) => orion_tui::run_worktree(name.join(" "), base, project),
        Some(Command::Spawn { presets: true, .. }) => orion_tui::run_list_presets(),
        Some(Command::Spawn {
            task,
            kind,
            worktree,
            base,
            project,
            preset,
            account,
            presets: false,
        }) => orion_tui::run_spawn(
            task.join(" "),
            orion_tui::verbs::SpawnOptions {
                kind,
                worktree,
                base,
                project,
                preset,
                account,
            },
        ),
        Some(Command::Sessions {
            all,
            project,
            account,
        }) => orion_tui::run_sessions(all, project, account),
        Some(Command::Last { session }) => orion_tui::run_last(session),
        Some(Command::Tell {
            session,
            text,
            anyway,
        }) => orion_tui::run_tell(session, text.join(" "), anyway),
        Some(Command::Answer {
            session,
            approve,
            option,
            text,
            steer,
        }) => {
            let answer = match (approve, option, text, steer) {
                (true, ..) => orion_core::Answer::ApprovePlan,
                (_, Some(n), ..) => orion_core::Answer::Option(n as usize - 1),
                (_, _, Some(words), _) => orion_core::Answer::Text(words),
                (_, _, _, Some(words)) => orion_core::Answer::Steer(words),
                _ => {
                    eprintln!("say how: --approve, --option N, --text \"…\" or --steer \"…\"");
                    std::process::exit(2);
                }
            };
            orion_tui::run_answer(session, answer)
        }
        Some(Command::Accounts) => orion_tui::run_accounts(),
        Some(Command::Continue { session, on, then }) => orion_tui::run_continue(session, on, then),
        Some(Command::Open { files }) => orion_tui::run_open(files),
        Some(Command::Run {
            command,
            stop,
            restart,
            status,
        }) => {
            use orion_core::protocol::AgentRunAction;
            orion_tui::run_agent_run(if stop {
                AgentRunAction::Stop
            } else if restart {
                AgentRunAction::Restart
            } else if status {
                AgentRunAction::Status
            } else {
                AgentRunAction::Start(command.join(" "))
            })
        }
        Some(Command::Autofix(AutofixCommand::StandDown { reason })) => {
            orion_tui::run_stand_down(reason.join(" "))
        }
        Some(Command::Pr(PrCommand::Facts(op))) => orion_tui::run_pr_facts(match op {
            PrFactsCommand::Init => orion_tui::PrFactsOp::Init,
            PrFactsCommand::Set { file, pr } => orion_tui::PrFactsOp::Set { file, pr },
        }),
        Some(Command::Pr(PrCommand::Pictures { pr })) => orion_tui::run_pr_pictures(pr),
        Some(Command::Knowledge(KnowledgeCommand::For { paths, project })) => {
            orion_tui::knowledge::cli_for(paths, project)
        }
        Some(Command::Knowledge(KnowledgeCommand::Note { file, pr })) => {
            orion_tui::knowledge::cli_note(file, pr)
        }
        Some(Command::Knowledge(KnowledgeCommand::Backfill { project, since })) => {
            orion_tui::knowledge::cli_backfill(project, since)
        }
        Some(Command::Knowledge(KnowledgeCommand::Consolidate { project })) => {
            orion_tui::knowledge::cli_consolidate(project)
        }
        Some(Command::Factory(FactoryCommand::Skip { target, backlog })) => {
            // Read-only, straight from the daemon's database: the sessions
            // named so, and where each project's Linear key lives.
            let db = orion_core::paths::db_path();
            let found = orion_daemon::store::Store::skip_lookup(&db, &target)?;
            let known = orion_tui::FactoryKnown {
                named: found.named,
                live: found.live,
                projects: found.projects,
                worktrees: found.worktrees,
            };
            orion_tui::run_factory_skip(target, backlog, known)
        }
        Some(Command::OpenLink { url }) => {
            // The session's account, from the database the daemon keeps:
            // read-only, and no round trip. A miss opens the default way.
            let agent = orion_core::env::non_empty(orion_core::env::AGENT_ID);
            let account = |id: &str| {
                orion_daemon::store::Store::agent_account(&orion_core::paths::db_path(), id)
                    .ok()
                    .flatten()
            };
            if !orion_tui::open_link(&url, agent.as_deref(), account) {
                anyhow::bail!("couldn't open {url}");
            }
            Ok(())
        }
        Some(Command::Ssh { host, path }) => ssh::run_ssh(&host, path.as_deref()),
        Some(Command::Setup) => {
            orion_tui::reset_setup();
            run_tui(true)
        }
        Some(Command::Doctor { json }) => {
            if !orion_tui::run_doctor(json) {
                std::process::exit(1);
            }
            Ok(())
        }
        Some(Command::Upgrade { force }) => upgrade::run_upgrade(force),
        Some(Command::StaleDaemonNote) => {
            if orion_daemon::lifecycle::daemon_is_stale() {
                println!("note: the running daemon was built from older code.");
                println!("{}", upgrade::KILL_HINT);
            }
            Ok(())
        }
        Some(Command::ProtocolVersion) => {
            println!("{}", orion_core::PROTOCOL_VERSION);
            Ok(())
        }
        Some(Command::DaemonFingerprint) => {
            println!("{}", orion_daemon::lifecycle::BUILD_FINGERPRINT);
            Ok(())
        }
        Some(Command::App | Command::OpenApp) => orion_tui::open_app().map(|_| ()),
        None => match cli.dir {
            Some(dir) => orion_tui::run_add_project(dir),
            None => run_tui(false),
        },
    }
}

/// Record a fatal top-level error in the log file before it goes to stderr —
/// the TUI's stderr disappears with the terminal, the daemon's is /dev/null.
fn log_fatal<T>(result: Result<T>, log_path: &Path) -> Result<T> {
    if let Err(err) = &result {
        orion_core::crashlog::append(log_path, &format!("FATAL {err:#}"));
    }
    result
}

fn log_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_env(orion_core::env::LOG)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
}

/// How big a log may be when a process opens it. Past this the file is
/// set aside as `<name>.1` — the one before it dropped — and a new one
/// started, so the two together never hold more than this and one run's
/// worth: a daemon log grows by a few megabytes a month, and nothing else
/// ever trims it.
const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;

/// Set `log_path` aside as `<name>.1` once it is past `max` bytes. Only
/// ever at open: a process already writing it keeps its handle, and its
/// lines land in the file set aside. Best effort — a log that could not
/// be moved is appended to as before.
fn rotate_log(log_path: &Path, max: u64) {
    let past = std::fs::metadata(log_path).is_ok_and(|meta| meta.len() > max);
    if past {
        let mut aside = log_path.as_os_str().to_owned();
        aside.push(".1");
        let _ = std::fs::rename(log_path, aside);
    }
}

/// Route tracing to `log_path` (created on demand, appended, no ANSI) —
/// neither binary can log to the terminal: the TUI owns it and the daemon
/// has no stderr. A log past [`LOG_MAX_BYTES`] is set aside first
/// ([`rotate_log`]).
fn init_file_logging(log_path: &Path) -> Result<()> {
    std::fs::create_dir_all(orion_core::paths::log_dir())?;
    rotate_log(log_path, LOG_MAX_BYTES);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .with_writer(file)
        .with_ansi(false)
        .init();
    Ok(())
}

fn init_daemon_logging(foreground: bool) -> Result<()> {
    // The daemon runs detached with stderr on /dev/null — without this hook a
    // panic (on any thread, tokio workers included) leaves no trace.
    let log_path = orion_core::paths::daemon_log_path();
    orion_core::crashlog::install_panic_hook(log_path.clone());
    if foreground {
        tracing_subscriber::fmt()
            .with_env_filter(log_filter())
            .init();
        return Ok(());
    }
    init_file_logging(&log_path)
}

fn init_tui_logging() -> Result<()> {
    // Panic output to stderr dies with the alternate screen — capture it to
    // the log file. The TUI later wraps this hook with its terminal-restore,
    // so the chain on panic is: restore terminal → log to file → stderr.
    let log_path = orion_core::paths::tui_log_path();
    orion_core::crashlog::install_panic_hook(log_path.clone());
    // stdout belongs to the UI — log to file only.
    init_file_logging(&log_path)
}

/// The TUI, and what its exit asks for next.
/// Open the TUI — `setup` when `orion setup` asked for setup.
fn run_tui(setup: bool) -> Result<()> {
    // On a Mac orion lives in its own app: a bare `orion` in a terminal
    // opens it there and leaves the terminal. An upgrade moves an orion
    // kept in a terminal over the same way — it reopens orion, and the
    // reopening lands here, before anything of the new release is drawn.
    // Should the app not open, orion runs where it was started and says
    // why once it has drawn.
    let dev_build = upgrade::dev_build().is_some();
    if orion_tui::app_bundle::opens_in_app(dev_build) {
        match orion_tui::open_app() {
            Ok(orion_tui::app_bundle::Opened::Raised) if setup => {
                // A running app takes no new command: its orion shows
                // setup the next time it starts.
                eprintln!("orion: setup opens when Orion.app next starts — or run it now from its command palette: Run setup.");
                return Ok(());
            }
            Ok(_) => return Ok(()),
            Err(why) => orion_tui::app_bundle::note_not_opened(format!(
                "{why:#} — orion is in this terminal instead"
            )),
        }
    }
    init_tui_logging()?;
    let exit = log_fatal(orion_tui::run_tui(), &orion_core::paths::tui_log_path())?;
    match exit {
        // **Remote Machines** opened one: the TUI quit and restored the
        // terminal for ssh to use, and orion opens again when it ends (the
        // local daemon and its sessions stay up throughout).
        orion_tui::Exit::Ssh(entry) => {
            ssh::visit(&entry);
            log_fatal(orion_tui::relaunch(), &orion_core::paths::tui_log_path())
        }
        // **Restart orion**: the daemon goes, and a fresh
        // `orion` execs over us.
        orion_tui::Exit::Restart => {
            log_fatal(orion_tui::restart(), &orion_core::paths::tui_log_path())
        }
        // **Upgrade orion**: install, then reopen the TUI on the new
        // binary — restarting the daemon too, unless the new build carries
        // the very daemon code that is running.
        orion_tui::Exit::Upgrade => {
            upgrade::install_only()?;
            if upgrade::daemon_carries_over() {
                eprintln!("orion: the daemon is unchanged — reopening, sessions kept…");
                orion_tui::relaunch()
            } else {
                orion_tui::restart()
            }
        }
        orion_tui::Exit::Quit => {
            orion_tui::app_bundle::refresh_on_quit(dev_build);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A log past its cap is set aside as `.1` when it is next opened,
    /// taking the place of the one set aside before; one under it is left
    /// to be appended to.
    #[test]
    fn a_log_past_its_cap_is_set_aside_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("daemon.log");
        let aside = dir.path().join("daemon.log.1");
        std::fs::write(&log, "short").unwrap();
        rotate_log(&log, 10);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "short");
        assert!(!aside.exists());

        std::fs::write(&aside, "the one before").unwrap();
        std::fs::write(&log, "longer than ten bytes").unwrap();
        rotate_log(&log, 10);
        assert!(!log.exists(), "a new one starts");
        assert_eq!(
            std::fs::read_to_string(&aside).unwrap(),
            "longer than ten bytes"
        );
        rotate_log(&log, 10);
        assert!(aside.exists(), "no log is nothing to move");
    }
}
