pub mod accessibility;
pub mod agent_picker;
pub mod agent_presets;
pub mod app;
pub mod app_bundle;
pub mod automations;
pub mod base_sync;
pub mod branch_list;
pub mod branch_name;
pub mod browser_profiles;
pub mod build_cache;
pub mod checkout_read;
pub mod chores;
pub mod claude_accounts;
pub mod claude_catalogue;
pub mod clean_worktrees;
pub mod clipboard_image;
pub mod clone_repo;
pub mod codex_catalogue;
pub mod commit_list;
pub mod completion;
pub mod confetti;
pub mod config;
pub mod conflicts;
pub mod cursor_catalogue;
pub mod dictation;
pub mod diff_actions;
pub mod diff_doc;
pub mod diff_tree;
pub mod doc_select;
pub mod doctor;
pub mod dropped_files;
pub mod editor;
pub mod editor_term;
pub mod event_loop;
pub(crate) mod factory;
pub mod fetch;
pub mod field_mouse;
pub mod file_tabs;
pub mod flash;
pub mod fuzzy;
pub mod ghostty_config;
pub mod git_diff;
pub(crate) mod git_proc;
pub mod git_refs;
pub mod git_sync;
pub mod git_watch;
pub mod grep_search;
pub mod hints;
pub mod hosts;
pub mod install;
pub mod ipc;
pub mod key_combo;
pub mod keymap;
pub mod keys;
pub mod knowledge;
pub mod launcher;
pub mod linear;
pub mod linear_cache;
pub mod links;
pub mod list_filter;
pub(crate) mod list_hit;
mod machines;
pub mod markdown;
pub mod markdown_view;
pub mod mention;
pub mod microsoft;
pub mod model_cache;
pub mod nav;
pub mod needs_you;
pub mod onboard;
pub mod oneshot;
pub mod open_repo;
pub mod open_url;
pub mod outside_editor;
pub mod overlay_close;
pub mod palette;
pub mod paths_util;
pub mod perf;
pub mod phone;
pub mod pr_actions;
pub mod pr_body;
pub mod pr_cache;
pub mod pr_checkout;
pub mod pr_modal;
pub mod pr_preview;
pub mod pr_review;
pub mod pr_row;
pub mod pr_store;
pub mod pr_work;
pub mod preset_overlays;
pub mod presets_tab;
pub mod projects;
pub mod projects_tab;
pub mod pull_request;
pub mod quick_prompt;
pub mod recent_files;
pub mod remote;
pub mod remote_access;
pub mod review;
pub mod rule_review;
pub mod run_targets;
pub mod safari_profile;
pub mod saved_draft;
pub mod splash;
pub mod spotify;
pub mod stacks;
pub mod sync;
pub mod syntax;
pub mod takeaways_view;
pub mod text_input;
pub mod theme;
pub mod todos;
pub mod tree_browser;
pub mod ui;
pub mod update_check;
pub mod usage;
pub mod verbs;
pub mod view_jobs;
pub mod week_review;
pub mod whats_new;

use anyhow::Result;

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}

/// `orion config <command>`, as the CLI parsed it.
#[derive(Debug, Clone)]
pub enum ConfigOp {
    Path,
}

/// `orion config path`: where each settings file lives.
pub fn run_config(op: ConfigOp) -> Result<()> {
    use orion_core::paths::{
        CONFIG_FILE_NAME, CONFIG_LOCAL_FILE_NAME, PRESETS_FILE_NAME, SSH_HOSTS_FILE_NAME,
    };
    match op {
        ConfigOp::Path => {
            for (label, path) in [
                (CONFIG_FILE_NAME, orion_core::paths::config_path()),
                (
                    CONFIG_LOCAL_FILE_NAME,
                    orion_core::paths::config_local_path(),
                ),
                (PRESETS_FILE_NAME, agent_presets::store_path()),
                (SSH_HOSTS_FILE_NAME, hosts::store_path()),
            ] {
                println!("{label:<20}{}", path.display());
            }
            Ok(())
        }
    }
}

/// `orion pr facts init|set`, as the CLI parsed it.
pub use pr_body::cli::FactsOp as PrFactsOp;

/// `orion pr facts init|set`: the agent hands orion a pull request's
/// facts (see [`pr_body::cli`]).
pub fn run_pr_facts(op: PrFactsOp) -> Result<()> {
    pr_body::cli::run(op)
}

/// `orion pr pictures [--pr <PR>]`: send this checkout's pictures flow by
/// the repo's contract (see [`pr_body::flow`]).
pub fn run_pr_pictures(pr: Option<String>) -> Result<()> {
    runtime()?.block_on(pr_body::flow::cli(pr))
}

pub use automations::linear_builder::skip::Known as FactoryKnown;

/// `orion factory skip <ticket or session> [--backlog]`: **Not for orion**
/// from a shell (see `automations::linear_builder::skip`).
/// `known` is what the daemon's database says of sessions, projects and
/// worktrees.
pub fn run_factory_skip(target: String, backlog: bool, known: FactoryKnown) -> Result<()> {
    use automations::linear_builder::skip;
    let mut live = skip::Live(known);
    let path = skip::ledger_path();
    runtime()?
        .block_on(skip::skip(
            &path,
            &target,
            backlog,
            &mut live,
            &mut |line| println!("{line}"),
        ))
        .map_err(|why| anyhow::anyhow!(why))
}

/// `orion doctor [--json]`: what this machine has of what orion leans on,
/// a line each with the fix for whatever is missing (see [`doctor`]).
/// False when something orion can't do without is missing.
pub fn run_doctor(json: bool) -> bool {
    doctor::run(json)
}

/// `orion setup`: forget that setup was seen, so the TUI about to start
/// opens it again.
pub fn reset_setup() {
    let mut cfg = config::Config::load();
    cfg.onboarded = false;
    let _ = cfg.save();
}

pub use event_loop::Exit;

/// Entry point for the TUI client. Terminal setup/teardown lives here so the
/// binary crate stays a thin arg-parser. The [`Exit`] says what the caller
/// does next, the terminal already restored: nothing, `orion ssh` at a
/// machine, or [`restart`].
pub fn run_tui() -> Result<Exit> {
    runtime()?.block_on(event_loop::run_app())
}

/// Open orion in its own app, in this folder, and say so — whenever a bare
/// `orion` is started in a terminal on a Mac ([`app_bundle::opens_in_app`]),
/// from `install.sh` on a first
/// install (`orion _open-in-ghostty`) and from `orion app`. The daemon and
/// its sessions stay up; the new window attaches to them. See
/// [`app_bundle`].
pub fn open_app() -> Result<app_bundle::Opened> {
    use app_bundle::Opened;
    let opened =
        app_bundle::open().map_err(|why| anyhow::anyhow!("couldn't open Orion.app: {why}"))?;
    match opened {
        Opened::Started => {
            eprintln!("orion: opened in Orion.app, its own app — you can close this window.")
        }
        Opened::Raised => {
            eprintln!("orion: Orion.app is already open — brought it to the front.")
        }
    }
    Ok(opened)
}

/// **Restart orion** (`⌘⇧R`), once the TUI has quit and restored the
/// terminal: stop the daemon and every session in it, as `orion kill`
/// does, then exec this binary again with the arguments it was started
/// with. The new client finds no daemon and spawns a fresh one from the
/// binary on disk — a rebuilt or upgraded orion included. Agents cut off
/// mid-turn are resumed by the new daemon as it boots and told to carry
/// on; the rest resume on their next attach; terminals start a new shell.
/// Only returns when the exec fails.
pub fn restart() -> Result<()> {
    eprintln!("orion: restarting…");
    runtime()?.block_on(ipc::kill_daemon())?;
    relaunch()
}

/// Run `cmd` on this terminal and wait for it to end, `^C` its own to take.
/// One that ended badly may have left the terminal as its screen had it, so
/// that is put right.
pub fn run_attached(cmd: &mut std::process::Command) -> Result<std::process::ExitStatus> {
    let status = runtime()?.block_on(async {
        // Caught here, so it can't end orion; the child starts with it
        // uncaught.
        let _caught = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        cmd.status()
    })?;
    if !status.success() {
        event_loop::leave_child_screen();
    }
    Ok(status)
}

/// Exec this binary again with the arguments it was started with, the
/// daemon left as it is. Only returns when the exec fails.
pub fn relaunch() -> Result<()> {
    use anyhow::Context as _;
    use std::os::unix::process::CommandExt as _;
    let mut args = std::env::args_os();
    // argv[0] over `current_exe`: a binary replaced since launch is the
    // one wanted.
    let program = match args.next() {
        Some(arg0) => std::path::PathBuf::from(arg0),
        None => std::env::current_exe().context("resolve current_exe")?,
    };
    let mut cmd = std::process::Command::new(&program);
    app_bundle::carry_inside(&mut cmd);
    let err = cmd.args(args).exec();
    Err(err).with_context(|| format!("restart {}", program.display()))
}

/// Post-upgrade daemon handoff: shut the daemon down only when it holds no
/// live sessions (see `ipc::shutdown_if_idle`).
pub fn shutdown_daemon_if_idle() -> Result<ipc::IdleShutdown> {
    runtime()?.block_on(ipc::shutdown_if_idle())
}

/// `orion rename` — agent-side session titling (see `ipc::rename_current_agent`).
/// `mode` is the CLI's `--force`, decided where the flag is parsed.
pub fn run_rename(title: String, mode: RenameMode) -> Result<()> {
    runtime()?.block_on(ipc::rename_current_agent(&title, mode))
}

/// `orion worktree [name] [--base <ref>] [--project <name>]` — move the
/// current agent session into a worktree of its project, or of the one
/// `--project` names (see `ipc::enter_worktree_for_current_agent`).
pub fn run_worktree(name: String, base: Option<String>, project: Option<String>) -> Result<()> {
    runtime()?.block_on(ipc::enter_worktree_for_current_agent(&name, base, project))
}

/// `orion autofix stand-down <reason>` — an autofix session leaving its
/// fix to the session already on it (see
/// `ipc::stand_down_current_agent`).
pub fn run_stand_down(reason: String) -> Result<()> {
    runtime()?.block_on(ipc::stand_down_current_agent(&reason))
}

/// `orion open <file>…` — show files in every attached TUI's FILE TABS
/// (see `ipc::open_files_for_current_agent`).
pub fn run_open(files: Vec<String>) -> Result<()> {
    runtime()?.block_on(ipc::open_files_for_current_agent(&files))
}

/// `orion run <command>` / `--stop` / `--restart` / `--status` — the
/// agent's checkout's stack started in, stopped from or restarted in its
/// run line, or said up or down (see `ipc::agent_run_for_current_agent`).
pub fn run_agent_run(action: orion_core::protocol::AgentRunAction) -> Result<()> {
    runtime()?.block_on(ipc::agent_run_for_current_agent(action))
}

/// `orion open-link <url>` — a link a session's CLI opens itself, through
/// the LINK SHIM its `BROWSER` names, opened in the browser its account's
/// **Open links in** picks (see `open_url::open_link`). `agent` is the
/// session's `ORION_AGENT_ID`, `account` how its account is found. False
/// when it couldn't be opened.
pub fn open_link(
    url: &str,
    agent: Option<&str>,
    account: impl FnOnce(&str) -> Option<String>,
) -> bool {
    open_url::open_link(
        url,
        agent,
        account,
        config::Config::load,
        open_url::Opening::run,
    )
}

/// `orion spawn "<task>" [--kind <kind>] [--worktree <name> [--base <ref>]]
/// [--project <name>]` — start a new agent session beside the current one,
/// in another worktree of its project, or in another project (see
/// `ipc::spawn_sibling_for_current_agent`). `kind` is the CLI's `--kind`,
/// already parsed where the flag is.
pub fn run_spawn(task: String, opts: verbs::SpawnOptions) -> Result<()> {
    let presets = match opts.preset {
        Some(_) => agent_presets::load_seeded(),
        None => Vec::new(),
    };
    let all = config::Config::load().harness_registry();
    let (task, launch) = verbs::spawn_launch(&task, &opts, &presets, &all)?;
    runtime()?.block_on(ipc::spawn_sibling_for_current_agent(
        &task,
        launch,
        opts.worktree,
        opts.base,
        opts.project,
    ))
}

/// `orion spawn --presets`: the presets a spawn can start from.
pub fn run_list_presets() -> Result<()> {
    println!("{}", verbs::presets_text(&agent_presets::load_seeded()));
    Ok(())
}

/// `orion sessions` (see [`verbs::sessions`]).
pub fn run_sessions(all: bool, project: Option<String>, account: Option<String>) -> Result<()> {
    runtime()?.block_on(verbs::sessions(all, project, account))
}

/// `orion last <session>` (see [`verbs::last`]).
pub fn run_last(session: String) -> Result<()> {
    runtime()?.block_on(verbs::last(&session))
}

/// `orion tell <session> <text>` (see [`verbs::tell`]).
pub fn run_tell(session: String, text: String, anyway: bool) -> Result<()> {
    runtime()?.block_on(verbs::tell(&session, &text, anyway))
}

/// `orion answer <session> …` (see [`verbs::answer`]).
pub fn run_answer(session: String, answer: orion_core::Answer) -> Result<()> {
    runtime()?.block_on(verbs::answer(&session, answer))
}

/// `orion accounts` (see [`verbs::accounts`]).
pub fn run_accounts() -> Result<()> {
    runtime()?.block_on(verbs::accounts())
}

/// `orion continue <session> --on <account>` (see [`verbs::continue_on`]).
pub fn run_continue(session: String, account: String, then: Option<String>) -> Result<()> {
    runtime()?.block_on(verbs::continue_on(&session, &account, then))
}

/// `orion add <dir>` / bare `orion <dir>` — register a directory as a
/// project (see `ipc::add_project`).
pub fn run_add_project(path: String) -> Result<()> {
    runtime()?.block_on(ipc::add_project(&path))
}

pub use ipc::RenameMode;

/// `orion kill`.
pub fn run_kill() -> Result<()> {
    runtime()?.block_on(async {
        if ipc::kill_daemon().await? {
            println!("orion daemon shut down");
        } else {
            println!("no orion daemon running");
        }
        Ok(())
    })
}
