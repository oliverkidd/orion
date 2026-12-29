//! Git worktree operations — shelled out to the `git` CLI on purpose:
//! libgit2's worktree support lags git's, these are rare user-initiated ops,
//! and git's stderr is the best error message we could show.

use anyhow::{anyhow, bail, Result};
use orion_core::AUTO_BASE;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

/// Shown when the `git` binary itself is missing. Every other git failure
/// carries git's own stderr; this one git never gets to print, so spelling out
/// the fix is on us — otherwise the user sees "No such file or directory" and
/// blames the directory they just picked. Kept to one line: the TUI shows it
/// in the footer flash, which truncates.
pub const GIT_MISSING: &str =
    "git was not found on your PATH — orion needs it. Install git (https://git-scm.com/downloads), then restart orion.";

/// True when `err` came from `git` being absent, so callers can pass the
/// message through instead of layering their own (wrong) explanation on top.
pub fn is_missing(err: &anyhow::Error) -> bool {
    err.chain().any(|c| c.to_string() == GIT_MISSING)
}

/// `git` never even started. NotFound means the binary isn't installed — the
/// one git failure with no stderr to quote, so the explanation has to be ours.
fn spawn_err(e: std::io::Error) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        anyhow!(GIT_MISSING)
    } else {
        anyhow::Error::new(e).context("run git")
    }
}

async fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .await
        .map_err(spawn_err)?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `git init` an existing directory.
pub async fn init(path: &Path) -> Result<()> {
    git(path, &["init"]).await?;
    Ok(())
}

/// Verify `path` is inside a git repo and return its toplevel.
pub async fn repo_toplevel(path: &Path) -> Result<PathBuf> {
    let out = git(path, &["rev-parse", "--show-toplevel"]).await?;
    Ok(PathBuf::from(out.trim()))
}

#[derive(Debug, Clone)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub branch: String,
}

/// Parse `git worktree list --porcelain`. The first entry is the main
/// checkout. Linked checkouts that are not the user's are left out, so the
/// grid never adopts them (or links `.env` files into them): ones git marks
/// prunable (directory gone), a tool's scratch checkouts in the system
/// temp dir — fallow's audit caches, say — the checkouts Claude's
/// isolated subagents run in (see [`without_subagent_checkouts`]), and the
/// DAEMON's SPARE WORKTREES ([`list_spare_worktrees`] lists those).
pub async fn list_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>> {
    let out = git(repo, &["worktree", "list", "--porcelain"]).await?;
    let entries = without_scratch(parse_worktree_list(&out), &temp_roots());
    let mut entries = without_subagent_checkouts(entries);
    // A SPARE WORKTREE is the DAEMON's own until a launch takes it, and
    // the take renames its branch before the row goes in.
    entries.retain(|e| !orion_core::is_spare_branch(&e.branch));
    for entry in &mut entries {
        if !is_detached_label(&entry.branch) {
            continue;
        }
        if let Some(branch) = rebasing_branch(&entry.path).await {
            entry.branch = branch;
        }
    }
    Ok(entries)
}

/// The parse behind `list_worktrees`, kept free of git so it can be pinned
/// against captured porcelain output: one stanza per checkout, `worktree
/// <path>` first, then `HEAD <sha>` and either `branch refs/heads/<name>`
/// or `detached`, separated by blank lines. A stanza with a `prunable` line
/// is dropped: its directory is gone, so there is nothing to show.
fn parse_worktree_list(out: &str) -> Vec<WorktreeEntry> {
    /// Close out the stanza in progress, if one is open: a `branch` line
    /// named it, otherwise it is a detached HEAD. The next `worktree` line
    /// closes one stanza and the end of the output closes the last.
    fn close(
        entries: &mut Vec<WorktreeEntry>,
        path: Option<PathBuf>,
        branch: &mut Option<String>,
        head: Option<&str>,
        prunable: bool,
    ) {
        let branch = branch.take();
        if let (Some(path), false) = (path, prunable) {
            entries.push(WorktreeEntry {
                path,
                branch: branch.unwrap_or_else(|| detached_label(head)),
            });
        }
    }

    let mut entries = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut branch: Option<String> = None;
    let mut head: Option<String> = None;
    let mut prunable = false;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            close(
                &mut entries,
                path.take(),
                &mut branch,
                head.as_deref(),
                prunable,
            );
            head = None;
            prunable = false;
            path = Some(PathBuf::from(p));
        } else if let Some(sha) = line.strip_prefix("HEAD ") {
            head = Some(sha.to_string());
        } else if let Some(b) = line.strip_prefix("branch ") {
            branch = Some(b.trim_start_matches("refs/heads/").to_string());
        } else if line == "prunable" || line.starts_with("prunable ") {
            prunable = true;
        }
    }
    close(&mut entries, path, &mut branch, head.as_deref(), prunable);
    entries
}

/// The system temp dir as git may print it: as `TMPDIR` spells it and with
/// symlinks resolved (macOS's `/var/folders/…` is `/private/var/folders/…`),
/// plus `/tmp` both ways.
fn temp_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for dir in [std::env::temp_dir(), PathBuf::from("/tmp")] {
        if let Ok(canonical) = dir.canonicalize() {
            roots.push(canonical);
        }
        roots.push(dir);
    }
    roots
}

/// `entries` without the linked checkouts under one of `roots`. A repo whose
/// main checkout (the first entry) is itself in a temp dir — a test's, a
/// throwaway clone — keeps every worktree.
fn without_scratch(mut entries: Vec<WorktreeEntry>, roots: &[PathBuf]) -> Vec<WorktreeEntry> {
    let in_temp = |path: &Path| roots.iter().any(|root| path.starts_with(root));
    if entries.first().is_some_and(|main| !in_temp(&main.path)) {
        entries.retain(|e| !in_temp(&e.path));
    }
    entries
}

/// `entries` without the checkouts Claude makes for a subagent run with
/// worktree isolation: `<main>/.claude/worktrees/agent-<id>`. That subagent
/// lives inside its parent's process, so no orion session ever runs there —
/// adopted, the checkout is a worktree row reading "nothing running" for as
/// long as Claude keeps it. Claude's own EnterWorktree checkouts share the
/// directory under other names, and stay: a session that moves into one is
/// re-homed onto its row.
fn without_subagent_checkouts(mut entries: Vec<WorktreeEntry>) -> Vec<WorktreeEntry> {
    let Some(main) = entries.first().map(|e| e.path.clone()) else {
        return entries;
    };
    let dir = main.join(".claude").join("worktrees");
    entries.retain(|e| {
        let Ok(rest) = e.path.strip_prefix(&dir) else {
            return true;
        };
        !rest
            .to_str()
            .is_some_and(|name| name.starts_with("agent-") && !name.contains('/'))
    });
    entries
}

/// The repo's SPARE WORKTREES: its linked checkouts on a branch named
/// [`orion_core::SPARE_PREFIX`]…, in `git worktree list` order.
pub async fn list_spare_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>> {
    let mut entries = list_all_worktrees(repo).await?;
    entries.retain(|e| orion_core::is_spare_branch(&e.branch));
    Ok(entries)
}

/// Every checkout git lists for the repo whose directory is still there,
/// whatever its branch — a spare a launch took keeps its `orion-spare-…`
/// directory under its new branch, so only this tells it from a stray.
pub async fn list_all_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>> {
    let out = git(repo, &["worktree", "list", "--porcelain"]).await?;
    Ok(parse_worktree_list(&out))
}

/// The commit `rev` names, in full; None when it names none.
pub async fn rev_parse(repo: &Path, rev: &str) -> Option<String> {
    let commit = format!("{rev}^{{commit}}");
    let out = git(repo, &["rev-parse", "--verify", "--quiet", &commit])
        .await
        .ok()?;
    Some(out.trim().to_string())
}

/// Where a new worktree nobody named a base for starts: the ref
/// [`add_worktree_off_configured`] or [`add_worktree_off_default`] cut it
/// from — origin's copy of the project's **Base branch** `configured`,
/// else the local branch of that name, else `origin/HEAD`; with none
/// configured, what auto picks ([`auto_base`]). None is the
/// checkout's own HEAD: a repo with no origin. `fetch` fetches `origin`
/// first, and may ask it for its HEAD; either way the answer is read off
/// origin's refs as last fetched, so a fetch that fails — offline — names
/// the same ref as a look that never fetches, and a SPARE WORKTREE's base
/// never flips between the two.
pub async fn new_worktree_base(
    repo: &Path,
    configured: Option<&str>,
    fetch: bool,
) -> Option<String> {
    let origin = git(repo, &["remote", "get-url", "origin"]).await.is_ok();
    if origin && fetch {
        fetch_origin_if_any(repo).await;
    }
    if let Some(configured) = configured {
        if let Some(remote) = origin_branch(repo, configured).await {
            return Some(remote);
        }
        if local_branch(repo, configured).await {
            return Some(configured.to_string());
        }
    } else if let Some(auto) = origin_branch(repo, AUTO_BASE).await {
        return Some(auto);
    }
    match (origin, fetch) {
        (false, _) => None,
        (true, true) => origin_head(repo).await,
        // A look between fetches asks the remote nothing.
        (true, false) => recorded_origin_head(repo).await,
    }
}

/// Cut a SPARE WORKTREE: a new branch `branch` at commit `start`, checked
/// out in the WORKTREE DIR under the branch's own name, tracking nothing —
/// once a launch takes it, it is that launch's new work, like any branch
/// cut off the base ([`add_worktree_off_default`]).
pub async fn add_spare_worktree(repo: &Path, branch: &str, start: &str) -> Result<PathBuf> {
    add_worktree_inner(repo, branch, Some(start), false).await
}

/// Whether `name` is already a branch here or on `origin` (as last
/// fetched): a new worktree of that name would check it out rather than
/// cut it ([`add_worktree_off_default`]).
pub async fn branch_taken(repo: &Path, name: &str) -> bool {
    local_branch(repo, name).await || origin_branch(repo, name).await.is_some()
}

/// `git branch -m <from> <to>`: what a SPARE WORKTREE's branch becomes
/// when a launch takes it. git moves the checkout's HEAD with it.
pub async fn rename_branch(repo: &Path, from: &str, to: &str) -> Result<()> {
    git(repo, &["branch", "-m", from, to]).await?;
    Ok(())
}

/// The branch `checkout` has checked out; None for a detached HEAD.
pub async fn current_branch(checkout: &Path) -> Option<String> {
    let out = git(checkout, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .ok()?;
    Some(out.trim().to_string())
}

/// `git reset --hard <commit>` in `checkout`: its branch, index and files
/// moved to `commit`, untracked and ignored files left where they are —
/// what a SPARE WORKTREE's refresh does when its base moves.
pub async fn reset_hard(checkout: &Path, commit: &str) -> Result<()> {
    git(checkout, &["reset", "--hard", "--quiet", commit]).await?;
    Ok(())
}

/// The repo's SPARE WORKTREE branches, each with whether some checkout
/// has it checked out.
pub async fn spare_branches(repo: &Path) -> Result<Vec<(String, bool)>> {
    let pattern = format!("refs/heads/{}*", orion_core::SPARE_PREFIX);
    let out = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname:short)%00%(worktreepath)",
            &pattern,
        ],
    )
    .await?;
    Ok(out
        .lines()
        .filter_map(|line| line.split_once('\0'))
        .map(|(branch, checkout)| (branch.to_string(), !checkout.is_empty()))
        .collect())
}

/// Take a SPARE WORKTREE off the disk: its checkout, whatever is in it,
/// then its branch. A checkout already gone is pruned from git's list
/// instead. Each step is tried whatever the one before it did; the first
/// failure is the answer.
pub async fn remove_spare_worktree(repo: &Path, path: &Path, branch: &str) -> Result<()> {
    let mut result = remove_worktree(repo, path, true).await;
    if path.exists() {
        // What git would not take — a checkout it no longer lists.
        if let Err(e) = tokio::fs::remove_dir_all(path).await {
            result = result.and(Err(e.into()));
        }
    }
    if local_branch(repo, branch).await {
        result = result.and(delete_branch(repo, branch).await);
    }
    result
}

/// `git branch -D <branch>`.
pub async fn delete_branch(repo: &Path, branch: &str) -> Result<()> {
    git(repo, &["branch", "-D", branch]).await?;
    Ok(())
}

/// The branch a paused rebase in `checkout` is replaying, if there is one —
/// read from the same state file `git status` uses to say "rebasing branch
/// X" while `git worktree list` calls the checkout detached. `None` for a
/// checkout that is not rebasing, is rebasing a detached HEAD, or is gone.
async fn rebasing_branch(checkout: &Path) -> Option<String> {
    // Per-worktree git dir: the rebase state lives under
    // `<repo>/.git/worktrees/<name>/` for a linked checkout, not in the
    // shared `.git`.
    let git_dir = git(checkout, &["rev-parse", "--absolute-git-dir"])
        .await
        .ok()?;
    let git_dir = Path::new(git_dir.trim());
    // `rebase-merge` is the default backend, `rebase-apply` the `--apply` one.
    ["rebase-merge", "rebase-apply"]
        .into_iter()
        .find_map(|state| {
            let name = std::fs::read_to_string(git_dir.join(state).join("head-name")).ok()?;
            // Rebasing with HEAD already detached writes "detached HEAD" here.
            Some(name.trim().strip_prefix("refs/heads/")?.to_string())
        })
}

/// Display name for a checkout with no branch (detached HEAD).
fn detached_label(head: Option<&str>) -> String {
    match head {
        Some(sha) => format!("detached @ {}", &sha[..sha.len().min(7)]),
        None => "(detached)".into(),
    }
}

/// Whether `branch` is a [`detached_label`] rather than a branch's name.
pub(crate) fn is_detached_label(branch: &str) -> bool {
    branch == "(detached)" || branch.starts_with("detached @ ")
}

/// The hidden folder beside the repo that holds the WORKTREES orion cuts
/// for every repo in that folder, one subfolder per repo.
pub const WORKTREES_FOLDER: &str = ".orion-worktrees";

/// Directory a new worktree for `branch` should live in:
/// `<repo>/../.orion-worktrees/<repo-name>/<branch>` (slashes in branch →
/// dashes). Hidden, on the repo's own disk — a move or a cut is a rename,
/// never a copy — and under the same parent folders the repo is, so tools
/// that read settings from parent folders see what they see in the repo.
pub fn worktree_dir(repo: &Path, branch: &str) -> PathBuf {
    let safe_branch = branch.replace('/', "-");
    worktrees_home(repo).join(safe_branch)
}

/// The folder every worktree of `repo` is cut into:
/// `<repo>/../.orion-worktrees/<repo-name>`.
pub fn worktrees_home(repo: &Path) -> PathBuf {
    repo_parent(repo)
        .join(WORKTREES_FOLDER)
        .join(repo_name(repo))
}

/// Where orion cut `repo`'s worktrees before they moved into
/// [`worktrees_home`]: `<repo>/../<repo-name>-worktrees`. Only the move
/// at boot (`relocate`) still reads it.
pub fn legacy_worktrees_home(repo: &Path) -> PathBuf {
    repo_parent(repo).join(format!("{}-worktrees", repo_name(repo)))
}

fn repo_name(repo: &Path) -> String {
    repo.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into())
}

fn repo_parent(repo: &Path) -> PathBuf {
    repo.parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Every linked checkout of `repo` git lists, spares and scratch ones
/// included, the main checkout left out: what the move at boot looks
/// through.
pub async fn linked_worktree_paths(repo: &Path) -> Result<Vec<PathBuf>> {
    let out = git(repo, &["worktree", "list", "--porcelain"]).await?;
    Ok(parse_worktree_list(&out)
        .into_iter()
        .skip(1)
        .map(|e| e.path)
        .collect())
}

/// `git worktree move <from> <to>`: the checkout and both halves of git's
/// record of it (its `.git` file, the repo's `worktrees/<name>/gitdir`)
/// move together. git refuses a locked checkout and one with submodules.
pub async fn move_worktree(repo: &Path, from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
    git(repo, &["worktree", "move", &from, &to]).await?;
    Ok(())
}

/// `git worktree add <path> -b <branch> [base]`. Falls back to checking out an
/// existing branch when `-b` fails because it already exists. `None` is
/// git's own default — the checkout's HEAD; a base that is a
/// remote-tracking branch becomes the new branch's upstream, as git does.
pub async fn add_worktree(repo: &Path, branch: &str, base: Option<&str>) -> Result<PathBuf> {
    add_worktree_inner(repo, branch, base, true).await
}

/// `add_worktree` for a branch nobody named a base for: it starts at
/// origin's fetched `dev`, else its `origin/HEAD` (see `default_base`) —
/// what everyone else sees — instead of the ROOT WORKTREE's HEAD, which is
/// routinely commits behind or on some other branch. Cut with `--no-track`: the branch is
/// new work, not a copy of main, and a branch tracking `origin/main`
/// aims its first `git push` at main (`push.default=simple` refuses it,
/// `upstream` sends it). Falls back to HEAD when there is no `origin` or
/// the fetch fails (offline). A name origin already has as a branch — and
/// nothing local does — is that branch checked out, tracking it
/// (`remote_only_branch`), never a fresh one cut over it.
pub async fn add_worktree_off_default(repo: &Path, branch: &str) -> Result<PathBuf> {
    let base = default_base(repo).await;
    if let Some(remote) = remote_only_branch(repo, branch).await {
        return add_worktree_inner(repo, branch, Some(&remote), true).await;
    }
    add_worktree_inner(repo, branch, base.as_deref(), false).await
}

/// `add_worktree` for a base the caller named (`orion worktree --base
/// <ref>`). `origin` is fetched first, and a branch origin has — `main`,
/// `release` — means origin's copy of it, `origin/main`, never the
/// checkout's local branch of that name: that one is whatever this
/// checkout last pulled, routinely commits behind. Cut with `--no-track`
/// like a default-base worktree, for the same reason. A ref origin has no
/// branch for — a tag, a SHA, a local-only branch, an explicit `origin/x`,
/// or `HEAD` (always this checkout's) — is used as named and tracks as git
/// decides. The rewrite does not wait on the fetch succeeding: offline,
/// `origin/main` as last fetched is still never behind the local branch's
/// last pull, and the daemon log says the fetch failed.
pub async fn add_worktree_off_ref(repo: &Path, branch: &str, base: &str) -> Result<PathBuf> {
    fetch_origin_if_any(repo).await;
    match origin_branch(repo, base).await {
        Some(remote) => add_worktree_inner(repo, branch, Some(&remote), false).await,
        None => add_worktree_inner(repo, branch, Some(base), true).await,
    }
}

/// `add_worktree` for a branch nobody named a base for when the
/// project's **Base branch** names one (`dev`, `master`): the
/// stand-in for `origin/HEAD` in repos whose default branch is not what
/// origin says, or that have no origin at all. Resolved like `--base`:
/// `origin` is fetched first, and origin's copy of the branch
/// (`origin/master`) wins over the checkout's local one, which is whatever
/// it last pulled — cut with `--no-track`, for the reason
/// `add_worktree_off_default` gives. A branch origin lacks that the
/// checkout has locally is used as named. A repo with no branch of that
/// name at all — one renamed since it was set — does not fail the `n`: it
/// falls back to the fetched `origin/HEAD`, and the daemon log says which
/// repo ignored it.
/// A name origin already has is checked out, as `add_worktree_off_default`
/// does.
pub async fn add_worktree_off_configured(
    repo: &Path,
    branch: &str,
    configured: &str,
) -> Result<PathBuf> {
    let fetched = fetch_origin_if_any(repo).await;
    if let Some(remote) = remote_only_branch(repo, branch).await {
        return add_worktree_inner(repo, branch, Some(&remote), true).await;
    }
    if let Some(remote) = origin_branch(repo, configured).await {
        return add_worktree_inner(repo, branch, Some(&remote), false).await;
    }
    if local_branch(repo, configured).await {
        return add_worktree_inner(repo, branch, Some(configured), true).await;
    }
    tracing::warn!(
        repo = %repo.display(),
        base = configured,
        "configured worktree base branch is not in this repo; branching from origin's default"
    );
    let base = if fetched {
        origin_head(repo).await
    } else {
        None
    };
    add_worktree_inner(repo, branch, base.as_deref(), false).await
}

async fn add_worktree_inner(
    repo: &Path,
    branch: &str,
    base: Option<&str>,
    track: bool,
) -> Result<PathBuf> {
    let path = worktree_dir(repo, branch);
    if path.exists() {
        bail!("worktree path already exists: {}", path.display());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let path_str = path.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "add", &path_str];
    if !track {
        args.push("--no-track");
    }
    args.extend(["-b", branch]);
    if let Some(base) = base {
        args.push(base);
    }
    match git(repo, &args).await {
        Ok(_) => Ok(path),
        Err(e) if e.to_string().contains("already exists") => {
            // Branch exists: check it out instead of creating.
            git(repo, &["worktree", "add", &path_str, branch]).await?;
            Ok(path)
        }
        Err(e) => Err(e),
    }
}

/// How long `default_base` waits for a call that talks to the remote —
/// the fetch, and `remote set-head --auto` when `origin/HEAD` is unset —
/// before branching from local HEAD instead. They run under the DAEMON's
/// worktree lock, so a stalled connection must not hold every worktree op
/// with it.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(30);

/// The start point for a new branch when the caller named none: what auto
/// picks ([`auto_base`]), fetched first, so it is what `origin` has
/// right now (`origin/dev`, or `origin/main`) and not what the ROOT WORKTREE
/// happens to have pulled. `None` — git's own default, the checkout's
/// HEAD — when the repo has no `origin` or the fetch fails, which the
/// daemon log says; a worktree cut offline is better than none.
pub async fn default_base(repo: &Path) -> Option<String> {
    if !fetch_origin_if_any(repo).await {
        return None;
    }
    auto_base(repo).await
}

/// What a project whose **Base branch** is `auto` starts from: origin's
/// [`AUTO_BASE`] when it has one, else its default branch. The TUI's
/// `config::auto_base` reads the same two.
async fn auto_base(repo: &Path) -> Option<String> {
    match origin_branch(repo, AUTO_BASE).await {
        Some(dev) => Some(dev),
        None => origin_head(repo).await,
    }
}

/// `git fetch origin` when the repo has an `origin`: true when origin's
/// refs are what origin has right now. False — the reason in the daemon
/// log — when there is no origin or the fetch fails (offline), and the
/// caller makes do with what the checkout has.
async fn fetch_origin_if_any(repo: &Path) -> bool {
    if git(repo, &["remote", "get-url", "origin"]).await.is_err() {
        return false;
    }
    match fetch_origin(repo).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(
                repo = %repo.display(),
                error = %e,
                "fetch before worktree add failed; branching from what the checkout has"
            );
            false
        }
    }
}

/// `origin/<name>` when origin has a branch called `name`. None for a
/// name that is no origin branch — a tag, a SHA, a local-only branch, an
/// already-qualified `origin/x` — and for `HEAD`, which always means this
/// checkout's: `refs/remotes/origin/HEAD` exists too, and is not what
/// anyone naming HEAD means.
async fn origin_branch(repo: &Path, name: &str) -> Option<String> {
    if name == "HEAD" {
        return None;
    }
    let full = format!("refs/remotes/origin/{name}");
    git(repo, &["rev-parse", "--verify", "--quiet", &full])
        .await
        .ok()?;
    Some(format!("origin/{name}"))
}

/// Whether the checkout has a local branch called `name`
/// (`refs/heads/<name>`). Only branches: the setting is a *branch* name,
/// and a tag or SHA that happened to share it is not what anyone meant.
async fn local_branch(repo: &Path, name: &str) -> bool {
    let full = format!("refs/heads/{name}");
    git(repo, &["rev-parse", "--verify", "--quiet", &full])
        .await
        .is_ok()
}

/// `git fetch origin`, killed and reported as an error past `REMOTE_TIMEOUT`.
async fn fetch_origin(repo: &Path) -> Result<()> {
    git_remote(repo, &["fetch", "--quiet", "origin"]).await?;
    Ok(())
}

/// `git` for a call that talks to the remote: the child is killed and the
/// call reported as an error past `REMOTE_TIMEOUT`, so a dropped
/// connection or a credential prompt with no tty degrades to the local
/// fallback instead of wedging the worktree lock.
async fn git_remote(repo: &Path, args: &[&str]) -> Result<String> {
    let run = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(REMOTE_TIMEOUT, run).await {
        Ok(output) => output.map_err(spawn_err)?,
        Err(_) => bail!(
            "git {} did not finish within {}s",
            args.join(" "),
            REMOTE_TIMEOUT.as_secs()
        ),
    };
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `origin/HEAD` as a short ref (`origin/main`). A repo whose remote was
/// added by hand (`git remote add`, a fresh push) has no such symref, so
/// one `git remote set-head origin --auto` — a remote round-trip, timeboxed
/// like the fetch — asks the remote which branch it means and records the
/// answer for next time. None when the remote has no HEAD or does not
/// answer in time.
async fn origin_head(repo: &Path) -> Option<String> {
    for attempt in 0..2 {
        if let Some(head) = recorded_origin_head(repo).await {
            return Some(head);
        }
        if attempt == 0
            && git_remote(repo, &["remote", "set-head", "origin", "--auto"])
                .await
                .is_err()
        {
            return None;
        }
    }
    None
}

/// `origin/HEAD` as this checkout has it recorded (`origin/main`), asking
/// the remote nothing.
async fn recorded_origin_head(repo: &Path) -> Option<String> {
    let out = git(
        repo,
        &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"],
    )
    .await
    .ok()?;
    let short = out.trim();
    (!short.is_empty()).then(|| short.to_string())
}

/// Check pull request `number`'s head branch `head` out into a new worktree
/// in the WORKTREE DIR layout — where every PR SESSION for it runs. Pure
/// git, two routes: a same-repo PR's branch is fetched from `origin` and
/// checked out tracking it (so a plain `git push` lands on the PR); a fork's
/// branch is not on `origin`, so the PR ref itself (`refs/pull/N/head`)
/// seeds a local branch of that name. A branch that already exists locally
/// is checked out as is — `add_worktree`'s own fallback — even offline.
///
/// A fork's `head` arrives under its owner's name (`givemeurhats/main` —
/// the client's `checkout_branch`), so it is never a branch `origin` has,
/// nor one of ours: the first fetch misses and the PR ref seeds it. That
/// branch has no upstream of its own, so it is given the one `gh pr
/// checkout` gives a fork's — `origin`, `refs/pull/N/head`
/// (`track_pr_ref`): `git pull` in the checkout then brings the
/// contributor's new commits in, and `gh pr view` there finds the pull
/// request, which a bare branch name never did for a fork — the
/// checkout's own PR ROW, its merge and its unread count hang on that.
pub async fn add_pr_worktree(repo: &Path, number: u64, head: &str) -> Result<PathBuf> {
    let local = git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{head}"),
        ],
    )
    .await
    .is_ok();
    // Both fetches talk to the remote under the DAEMON's worktree lock, so
    // they are bounded (`git_remote`): a stalled connection must not hold
    // every worktree op — and this launch's stand-in rows — with it.
    let pr_ref = format!("refs/pull/{number}/head");
    let mut from_pr_ref = false;
    let base = match git_remote(repo, &["fetch", "origin", head]).await {
        // The remote-tracking ref when the clone keeps one, so the new
        // branch tracks it; a single-branch clone's fetch writes only
        // FETCH_HEAD, and the tip it names is the base then.
        Ok(_) => match origin_branch(repo, head).await {
            Some(remote) => Some(remote),
            None => fetched_tip(repo).await,
        },
        Err(branch_err) => match git_remote(repo, &["fetch", "origin", &pr_ref]).await {
            Ok(_) => {
                from_pr_ref = true;
                fetched_tip(repo).await
            }
            Err(_) if local => None,
            Err(pr_err) => bail!(
                "could not fetch pull request #{number} ({head}) from origin: {pr_err} \
                 (branch: {branch_err})"
            ),
        },
    };
    let path = add_worktree(repo, head, base.as_deref()).await?;
    if from_pr_ref {
        track_pr_ref(repo, head, &pr_ref).await;
    }
    // A branch that was already here — this pull request reviewed before,
    // its worktree deleted since (a delete keeps the branch) — came up as
    // it was left, which is behind whatever the author pushed meanwhile:
    // the session would review commits `gh pr diff` no longer shows. The
    // checkout is seconds old and clean, so it fast-forwards to the
    // fetched tip; a branch with commits of its own is left as it is.
    if let (true, Some(tip)) = (local, base.as_deref()) {
        if let Err(error) = git(&path, &["merge", "--ff-only", "--quiet", tip]).await {
            tracing::info!(
                branch = head,
                error = %error,
                "a pull request's existing branch was not fast-forwarded to its fetched tip"
            );
        }
    }
    Ok(path)
}

/// The commit the fetch that just ran brought in, by SHA rather than as
/// `FETCH_HEAD` — which the next fetch anyone runs in this repo (an agent's,
/// the default-base fetch of another worktree op's tail) would repoint
/// before `git worktree add` read it.
async fn fetched_tip(repo: &Path) -> Option<String> {
    git(repo, &["rev-parse", "--verify", "--quiet", "FETCH_HEAD"])
        .await
        .ok()
        .map(|sha| sha.trim().to_string())
        .filter(|sha| !sha.is_empty())
}

/// Point `branch` — a fork pull request's local branch, seeded from
/// `pr_ref` — at that ref on `origin`, the upstream `gh pr checkout` gives
/// a fork it cannot push to. Left alone when the branch already has an
/// upstream (a checkout `gh` made, pushing to the fork itself). A failure
/// costs the checkout its `git pull` and its PR ROW, not the launch, so it
/// is logged rather than returned.
async fn track_pr_ref(repo: &Path, branch: &str, pr_ref: &str) {
    let merge = format!("branch.{branch}.merge");
    if config_get(repo, &merge).await.is_some() {
        return;
    }
    let remote = format!("branch.{branch}.remote");
    for (key, value) in [(remote.as_str(), "origin"), (merge.as_str(), pr_ref)] {
        if let Err(error) = git(repo, &["config", key, value]).await {
            tracing::warn!(
                repo = %repo.display(),
                branch,
                error = %error,
                "could not point a fork pull request's branch at its PR ref"
            );
            return;
        }
    }
}

/// The local branch name a picked branch lands on: `origin/feat-x` →
/// `feat-x`, anything else as named.
pub fn local_branch_name(name: &str) -> &str {
    name.strip_prefix("origin/").unwrap_or(name)
}

/// Check a branch that already exists — a teammate's, local or only on
/// `origin` — out into a new worktree in the WORKTREE DIR layout, as the
/// WORKTREE PICKER's branch rows ask. `name` is `feat-x` or
/// `origin/feat-x`; the checkout is on the local branch `feat-x` either
/// way, which is what the path and the returned name say.
///
/// `origin` is fetched first, so a branch pushed a minute ago is found. A
/// local branch is checked out as it is and fast-forwarded to origin's copy
/// when it is only behind (a branch with commits of its own stays where it
/// is, as `add_pr_worktree` leaves a kept one); a branch only origin has
/// becomes a local one tracking it, so a pull or push in the checkout talks
/// to the teammate's branch. A name neither has is an error — never a new
/// branch cut under it.
pub async fn add_branch_worktree(repo: &Path, name: &str) -> Result<(PathBuf, String)> {
    let local = local_branch_name(name.trim());
    if local.is_empty() {
        bail!("branch name is empty");
    }
    fetch_origin_if_any(repo).await;
    let remote = origin_branch(repo, local).await;
    let path = if local_branch(repo, local).await {
        let path = add_worktree(repo, local, None).await?;
        if let Some(remote) = remote.as_deref() {
            if let Err(error) = git(&path, &["merge", "--ff-only", "--quiet", remote]).await {
                tracing::info!(
                    branch = local,
                    error = %error,
                    "an existing branch was not fast-forwarded to origin's copy"
                );
            }
        }
        path
    } else if let Some(remote) = remote {
        add_worktree_inner(repo, local, Some(&remote), true).await?
    } else {
        bail!("no branch {local} here or on origin");
    };
    Ok((path, local.to_string()))
}

/// `origin/<branch>` when `branch` is someone's work rather than a new
/// name: origin has it and no local branch shadows it. A new worktree
/// named after it must check that branch out — cutting a fresh branch of
/// the same name off main would hide every commit on it. Asked after the
/// fetch, so a branch just pushed counts.
async fn remote_only_branch(repo: &Path, branch: &str) -> Option<String> {
    if local_branch(repo, branch).await {
        return None;
    }
    origin_branch(repo, branch).await
}

/// One git config value for `repo`, resolved the way git resolves it —
/// the repo's own `.git/config`, then the user's global file, then the
/// system's — or None when the key is unset (git exits 1 with nothing on
/// stderr), empty, or git itself is missing.
async fn config_get(repo: &Path, key: &str) -> Option<String> {
    git(repo, &["config", "--get", key])
        .await
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// How many files in `checkout` have uncommitted changes — staged,
/// unstaged or untracked, one `git status --porcelain` line each (an
/// untracked folder counts once). Ignored files are not changes.
pub async fn changed_files(checkout: &Path) -> Result<usize> {
    let out = git(checkout, &["status", "--porcelain"]).await?;
    Ok(out.lines().filter(|line| !line.is_empty()).count())
}

pub async fn remove_worktree(repo: &Path, worktree_path: &Path, force: bool) -> Result<()> {
    // Checkout already gone (manual rm -rf): `git worktree remove` would fail,
    // but the user's intent is already satisfied — just drop git's stale
    // bookkeeping so the entry leaves `git worktree list`.
    if !worktree_path.exists() {
        let _ = git(repo, &["worktree", "prune"]).await;
        return Ok(());
    }
    let path_str = worktree_path.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path_str);
    match git(repo, &args).await {
        Ok(_) => Ok(()),
        // Directory exists but git no longer tracks it as a worktree (already
        // pruned, or its .git link was destroyed). Nothing for git to remove;
        // prune any leftover metadata and let the caller drop its row. The
        // directory itself is left alone — deleting an untracked dir is not
        // ours to do.
        Err(e)
            if e.to_string().contains("is not a working tree")
                || e.to_string().contains("does not exist") =>
        {
            let _ = git(repo, &["worktree", "prune"]).await;
            Ok(())
        }
        // Locked by a session that ran `git worktree lock` (Claude Code locks
        // its worktree and a killed session never unlocks). The caller has
        // already killed this worktree's sessions, so the lock is stale —
        // unlock and retry rather than surfacing git's refusal.
        Err(e) if e.to_string().contains("locked working tree") => {
            git(repo, &["worktree", "unlock", &path_str]).await?;
            git(repo, &args).await?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn init_repo(dir: &Path) {
        git(dir, &["init", "-b", "main"]).await.unwrap();
        git(dir, &["config", "user.email", "t@t"]).await.unwrap();
        git(dir, &["config", "user.name", "t"]).await.unwrap();
        git(dir, &["commit", "--allow-empty", "-m", "init"])
            .await
            .unwrap();
    }

    /// Captured `git worktree list --porcelain` shape: the main checkout
    /// leads, a linked worktree on a branch follows, and a detached one
    /// gets the short-sha label instead of a branch name.
    #[test]
    fn parse_worktree_list_reads_branches_and_detached_heads() {
        let porcelain = "worktree /repo\n\
                         HEAD 0123456789abcdef0123456789abcdef01234567\n\
                         branch refs/heads/main\n\
                         \n\
                         worktree /repo-worktrees/feat\n\
                         HEAD fedcba9876543210fedcba9876543210fedcba98\n\
                         branch refs/heads/feat/x\n\
                         \n\
                         worktree /repo-worktrees/pinned\n\
                         HEAD abcdef0123456789abcdef0123456789abcdef01\n\
                         detached\n\
                         \n";
        let entries = parse_worktree_list(porcelain);
        let got: Vec<(&Path, &str)> = entries
            .iter()
            .map(|e| (e.path.as_path(), e.branch.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                (Path::new("/repo"), "main"),
                (Path::new("/repo-worktrees/feat"), "feat/x"),
                (Path::new("/repo-worktrees/pinned"), "detached @ abcdef0"),
            ]
        );
        // A trailing stanza with no blank line after it still closes.
        let entries = parse_worktree_list("worktree /only\nHEAD 1234567890\nbranch refs/heads/b");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].branch, "b");
        assert!(parse_worktree_list("").is_empty());
    }

    /// A stanza git marks prunable (its directory is gone) is not a
    /// checkout anyone can open, so it never becomes a row.
    #[test]
    fn parse_worktree_list_drops_prunable_stanzas() {
        let porcelain = "worktree /repo\n\
                         HEAD 0123456789abcdef0123456789abcdef01234567\n\
                         branch refs/heads/main\n\
                         \n\
                         worktree /gone\n\
                         HEAD fedcba9876543210fedcba9876543210fedcba98\n\
                         detached\n\
                         prunable gitdir file points to non-existent location\n\
                         \n\
                         worktree /repo-worktrees/feat\n\
                         HEAD abcdef0123456789abcdef0123456789abcdef01\n\
                         branch refs/heads/feat\n\
                         \n";
        let paths: Vec<PathBuf> = parse_worktree_list(porcelain)
            .into_iter()
            .map(|e| e.path)
            .collect();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/repo"),
                PathBuf::from("/repo-worktrees/feat")
            ]
        );
    }

    /// A tool's scratch checkouts in the temp dir (fallow's audit caches)
    /// are left out of a repo that lives elsewhere, and kept for a repo
    /// that is itself in a temp dir.
    #[test]
    fn without_scratch_drops_temp_worktrees_of_a_repo_outside_temp() {
        let entry = |path: &str| WorktreeEntry {
            path: PathBuf::from(path),
            branch: "b".into(),
        };
        let paths = |entries: Vec<WorktreeEntry>| -> Vec<PathBuf> {
            entries.into_iter().map(|e| e.path).collect()
        };
        let roots = [PathBuf::from("/private/var/folders/x/T")];

        let kept = without_scratch(
            vec![
                entry("/src/app"),
                entry("/private/var/folders/x/T/fallow-audit-base-cache-1"),
                entry("/src/app-worktrees/feat"),
            ],
            &roots,
        );
        assert_eq!(
            paths(kept),
            vec![
                PathBuf::from("/src/app"),
                PathBuf::from("/src/app-worktrees/feat")
            ]
        );

        let in_temp = vec![
            entry("/private/var/folders/x/T/repo"),
            entry("/private/var/folders/x/T/repo-worktrees/feat"),
        ];
        assert_eq!(without_scratch(in_temp, &roots).len(), 2);
        assert!(without_scratch(Vec::new(), &roots).is_empty());
    }

    /// A subagent's isolated checkout is left out; an EnterWorktree
    /// checkout beside it, and a linked checkout elsewhere, stay.
    #[test]
    fn without_subagent_checkouts_drops_only_claude_agent_worktrees() {
        let entry = |path: &str| WorktreeEntry {
            path: PathBuf::from(path),
            branch: "b".into(),
        };
        let kept: Vec<PathBuf> = without_subagent_checkouts(vec![
            entry("/src/app"),
            entry("/src/app/.claude/worktrees/agent-a3256dd47a2a96331"),
            entry("/src/app/.claude/worktrees/worktree-fix-login"),
            entry("/src/app-worktrees/agent-1"),
            entry("/src/other/.claude/worktrees/agent-x"),
        ])
        .into_iter()
        .map(|e| e.path)
        .collect();
        assert_eq!(
            kept,
            vec![
                PathBuf::from("/src/app"),
                PathBuf::from("/src/app/.claude/worktrees/worktree-fix-login"),
                PathBuf::from("/src/app-worktrees/agent-1"),
                PathBuf::from("/src/other/.claude/worktrees/agent-x"),
            ]
        );
        assert!(without_subagent_checkouts(Vec::new()).is_empty());
    }

    #[test]
    fn missing_git_binary_explains_the_install() {
        let err = spawn_err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No such file or directory (os error 2)",
        ));
        assert!(is_missing(&err), "{err:#}");
        assert!(err.to_string().contains("Install git"));
        // Still recognized once a caller layers its own context on top.
        assert!(is_missing(&err.context("open /some/dir")));
    }

    #[test]
    fn other_spawn_failures_are_not_reported_as_missing_git() {
        let err = spawn_err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Permission denied (os error 13)",
        ));
        assert!(!is_missing(&err), "{err:#}");
    }

    #[tokio::test]
    async fn git_errors_are_not_reported_as_missing_git() {
        let tmp = tempfile::tempdir().unwrap();
        // A real git that says "not a repository" must keep saying so.
        let err = repo_toplevel(tmp.path()).await.unwrap_err();
        assert!(!is_missing(&err), "{err:#}");
    }

    /// A rebase parks HEAD on the commits it replays, so for as long as it
    /// sits on a conflict `git worktree list` calls the checkout detached.
    /// The row must keep its branch name through that: the branch is coming
    /// back, and the worktree sync would otherwise rename the row twice per
    /// rebase and hide it from every lookup keyed on the name meanwhile.
    #[tokio::test]
    async fn a_paused_rebase_keeps_the_worktree_on_its_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        std::fs::write(repo.join("f"), "base\n").unwrap();
        git(&repo, &["add", "f"]).await.unwrap();
        git(&repo, &["commit", "-m", "base"]).await.unwrap();
        let wt = add_worktree(&repo, "topic", None).await.unwrap();
        // Both sides rewrite the same line, so the rebase has to stop.
        std::fs::write(wt.join("f"), "topic\n").unwrap();
        git(&wt, &["commit", "-am", "topic"]).await.unwrap();
        std::fs::write(repo.join("f"), "main\n").unwrap();
        git(&repo, &["commit", "-am", "main"]).await.unwrap();
        assert!(git(&wt, &["rebase", "main"]).await.is_err());
        // Precondition: git itself now reports no current branch there.
        let current = git(&wt, &["branch", "--show-current"]).await.unwrap();
        assert!(
            current.trim().is_empty(),
            "expected a detached HEAD mid-rebase"
        );

        // Paths come back canonical from git; the tempdir may be a symlink.
        let wt_canon = wt.canonicalize().unwrap();
        let branch_of = |entries: &[WorktreeEntry]| {
            entries
                .iter()
                .find(|e| e.path.canonicalize().ok() == Some(wt_canon.clone()))
                .map(|e| e.branch.clone())
                .expect("the worktree is listed")
        };

        let entries = list_worktrees(&repo).await.unwrap();
        assert_eq!(
            branch_of(&entries),
            "topic",
            "mid-rebase: still the branch's row"
        );

        git(&wt, &["rebase", "--abort"]).await.unwrap();
        let entries = list_worktrees(&repo).await.unwrap();
        assert_eq!(
            branch_of(&entries),
            "topic",
            "after: the ordinary branch line"
        );

        // A checkout that genuinely detached still says so.
        git(&wt, &["checkout", "--detach"]).await.unwrap();
        let entries = list_worktrees(&repo).await.unwrap();
        assert!(
            branch_of(&entries).starts_with("detached @ "),
            "a real detached HEAD is still labelled as one, got {:?}",
            branch_of(&entries)
        );
    }

    /// A bare `origin` beside `repo`, with `repo`'s `main` pushed and a
    /// `feat-x` branch that exists only there — the shape of a same-repo
    /// pull request whose branch nobody has fetched yet.
    /// Someone else lands a commit on origin's `main` from their own
    /// clone — nothing here fetches. The landed commit's sha.
    async fn land_on_origin(tmp: &Path, origin: &Path) -> String {
        let other = tmp.join("other");
        git(
            tmp,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        )
        .await
        .unwrap();
        git(&other, &["config", "user.email", "t@t"]).await.unwrap();
        git(&other, &["config", "user.name", "t"]).await.unwrap();
        git(
            &other,
            &["commit", "--allow-empty", "-m", "landed elsewhere"],
        )
        .await
        .unwrap();
        git(&other, &["push", "-q", "origin", "main"])
            .await
            .unwrap();
        git(&other, &["rev-parse", "HEAD"]).await.unwrap()
    }

    async fn add_bare_origin(repo: &Path, tmp: &Path) -> PathBuf {
        let origin = tmp.join("origin.git");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "--bare", "-b", "main"])
            .await
            .unwrap();
        let origin_str = origin.to_string_lossy().into_owned();
        git(repo, &["remote", "add", "origin", &origin_str])
            .await
            .unwrap();
        git(repo, &["push", "-u", "origin", "main"]).await.unwrap();
        git(repo, &["branch", "feat-x", "main"]).await.unwrap();
        git(repo, &["push", "origin", "feat-x"]).await.unwrap();
        git(repo, &["branch", "-D", "feat-x"]).await.unwrap();
        origin
    }

    /// A teammate pushes a commit to `branch` on origin; nothing of it is
    /// left locally but the remote-tracking ref. Returns the pushed tip.
    async fn push_teammate_commit(repo: &Path, branch: &str) -> String {
        git(repo, &["checkout", "-q", "-b", "teammate", "main"])
            .await
            .unwrap();
        git(repo, &["commit", "--allow-empty", "-m", "teammate work"])
            .await
            .unwrap();
        let refspec = format!("teammate:{branch}");
        git(repo, &["push", "-q", "origin", &refspec])
            .await
            .unwrap();
        let tip = git(repo, &["rev-parse", "HEAD"]).await.unwrap();
        git(repo, &["checkout", "-q", "main"]).await.unwrap();
        git(repo, &["branch", "-D", "teammate"]).await.unwrap();
        tip.trim().to_string()
    }

    async fn upstream_of(wt: &Path, branch: &str) -> String {
        let at = format!("{branch}@{{upstream}}");
        git(wt, &["rev-parse", "--abbrev-ref", &at])
            .await
            .unwrap()
            .trim()
            .to_string()
    }

    async fn head_of(wt: &Path) -> String {
        git(wt, &["rev-parse", "HEAD"])
            .await
            .unwrap()
            .trim()
            .to_string()
    }

    /// A branch only origin has — a teammate's — comes up as a local
    /// branch of that name on their commits, tracking theirs, however the
    /// picker spelled it.
    #[tokio::test]
    async fn add_branch_worktree_checks_out_a_branch_only_origin_has() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        add_bare_origin(&repo, tmp.path()).await;
        let tip = push_teammate_commit(&repo, "feat-x").await;

        let (wt, local) = add_branch_worktree(&repo, "origin/feat-x").await.unwrap();
        assert_eq!(local, "feat-x");
        assert_eq!(wt, worktree_dir(&repo, "feat-x"));
        assert_eq!(head_of(&wt).await, tip);
        assert_eq!(upstream_of(&wt, "feat-x").await, "origin/feat-x");
    }

    /// A local branch is checked out as it is: brought up to origin's
    /// copy when it is only behind, left alone when it has commits of its
    /// own.
    #[tokio::test]
    async fn add_branch_worktree_fast_forwards_only_a_branch_that_is_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        add_bare_origin(&repo, tmp.path()).await;
        git(&repo, &["branch", "behind", "main"]).await.unwrap();
        git(&repo, &["branch", "ahead", "main"]).await.unwrap();
        let behind_tip = push_teammate_commit(&repo, "behind").await;
        push_teammate_commit(&repo, "ahead").await;
        git(&repo, &["checkout", "-q", "ahead"]).await.unwrap();
        git(&repo, &["commit", "--allow-empty", "-m", "mine"])
            .await
            .unwrap();
        let mine = head_of(&repo).await;
        git(&repo, &["checkout", "-q", "main"]).await.unwrap();

        let (wt, _) = add_branch_worktree(&repo, "behind").await.unwrap();
        assert_eq!(head_of(&wt).await, behind_tip, "fast-forwarded");
        let (wt, _) = add_branch_worktree(&repo, "ahead").await.unwrap();
        assert_eq!(head_of(&wt).await, mine, "its own commit kept");
    }

    /// A name neither the checkout nor origin has is refused — never cut
    /// as a new branch — and leaves nothing on disk.
    #[tokio::test]
    async fn add_branch_worktree_refuses_a_branch_nobody_has() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        add_bare_origin(&repo, tmp.path()).await;

        let err = add_branch_worktree(&repo, "nowhere").await.unwrap_err();
        assert!(err.to_string().contains("no branch nowhere"), "{err}");
        assert!(!worktree_dir(&repo, "nowhere").exists());
        assert!(!local_branch(&repo, "nowhere").await);
    }

    /// A new worktree named after a branch only origin has is that branch,
    /// not a fresh one of the same name cut off main that hides the
    /// teammate's commits.
    #[tokio::test]
    async fn a_new_worktree_named_after_a_remote_branch_checks_it_out() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        add_bare_origin(&repo, tmp.path()).await;
        let tip = push_teammate_commit(&repo, "feat-x").await;

        let wt = add_worktree_off_default(&repo, "feat-x").await.unwrap();
        assert_eq!(head_of(&wt).await, tip);
        assert_eq!(upstream_of(&wt, "feat-x").await, "origin/feat-x");

        // A name origin lacks is still new work off main, tracking nothing.
        let wt = add_worktree_off_default(&repo, "fresh").await.unwrap();
        let main = git(&repo, &["rev-parse", "origin/main"]).await.unwrap();
        assert_eq!(head_of(&wt).await, main.trim());
        assert!(config_get(&repo, "branch.fresh.merge").await.is_none());
    }

    /// A same-repo PR: the branch comes from `origin` and the new checkout
    /// tracks it, so a `git push` from a PR SESSION lands on the PR.
    #[tokio::test]
    async fn add_pr_worktree_tracks_the_branch_on_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        add_bare_origin(&repo, tmp.path()).await;

        let wt = add_pr_worktree(&repo, 7, "feat-x").await.unwrap();
        assert_eq!(wt, worktree_dir(&repo, "feat-x"));
        let branch = git(&wt, &["branch", "--show-current"]).await.unwrap();
        assert_eq!(branch.trim(), "feat-x");
        let upstream = git(&wt, &["rev-parse", "--abbrev-ref", "feat-x@{upstream}"])
            .await
            .unwrap();
        assert_eq!(upstream.trim(), "origin/feat-x");
    }

    /// A fork PR: `origin` has no branch of that name, only the PR ref, so
    /// the checkout is seeded from `refs/pull/N/head` under the head's name.
    #[tokio::test]
    async fn add_pr_worktree_seeds_a_fork_branch_from_the_pr_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let origin = add_bare_origin(&repo, tmp.path()).await;
        // The fork's commit reaches origin only as the PR ref.
        git(&repo, &["commit", "--allow-empty", "-m", "fork work"])
            .await
            .unwrap();
        git(&repo, &["push", "origin", "HEAD:refs/pull/9/head"])
            .await
            .unwrap();
        git(&repo, &["reset", "--hard", "origin/main"])
            .await
            .unwrap();
        let expected = git(&origin, &["rev-parse", "refs/pull/9/head"])
            .await
            .unwrap();

        let wt = add_pr_worktree(&repo, 9, "their-fix").await.unwrap();
        let branch = git(&wt, &["branch", "--show-current"]).await.unwrap();
        assert_eq!(branch.trim(), "their-fix");
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head.trim(), expected.trim());
        // Its upstream is the PR ref, as `gh pr checkout` leaves a fork's:
        // what `git pull` and `gh pr view` in the checkout go by.
        assert_eq!(
            config_get(&repo, "branch.their-fix.remote")
                .await
                .as_deref(),
            Some("origin")
        );
        assert_eq!(
            config_get(&repo, "branch.their-fix.merge").await.as_deref(),
            Some("refs/pull/9/head")
        );

        // Neither route: no such PR, no such branch anywhere.
        let err = add_pr_worktree(&repo, 10, "nowhere").await.unwrap_err();
        assert!(err.to_string().contains("#10"), "{err}");
    }

    /// A pull request reviewed before: its worktree was deleted, its branch
    /// kept, and the author has pushed since. The new checkout comes up on
    /// what the pull request holds now, not on the commits of the last
    /// review — fast-forwarded, since a delete-and-recut leaves nothing of
    /// the user's on the branch.
    #[tokio::test]
    async fn add_pr_worktree_brings_a_kept_branch_up_to_the_fetched_tip() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let origin = add_bare_origin(&repo, tmp.path()).await;

        let wt = add_pr_worktree(&repo, 7, "feat-x").await.unwrap();
        let reviewed = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        remove_worktree(&repo, &wt, false).await.unwrap();
        assert!(local_branch(&repo, "feat-x").await, "the delete keeps it");

        // The author pushes another commit to the pull request's branch.
        git(&repo, &["checkout", "-q", "-b", "author", "origin/feat-x"])
            .await
            .unwrap();
        git(&repo, &["commit", "--allow-empty", "-m", "review feedback"])
            .await
            .unwrap();
        git(&repo, &["push", "-q", "origin", "author:feat-x"])
            .await
            .unwrap();
        git(&repo, &["checkout", "-q", "main"]).await.unwrap();
        git(&repo, &["branch", "-D", "author"]).await.unwrap();
        let pushed = git(&origin, &["rev-parse", "refs/heads/feat-x"])
            .await
            .unwrap();
        assert_ne!(reviewed.trim(), pushed.trim());

        let wt = add_pr_worktree(&repo, 7, "feat-x").await.unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(
            head.trim(),
            pushed.trim(),
            "what the pull request holds now"
        );
    }

    /// A fork's pull request from its own `main`: the client names the
    /// checkout's branch for its owner (`someone/main`), so it is neither
    /// the ROOT WORKTREE's `main` nor `origin/main` — the checkout holds
    /// the contributor's commit, on its own branch, in its own directory,
    /// and the root is left exactly where it was. A later `git pull` there
    /// follows the pull request.
    #[tokio::test]
    async fn add_pr_worktree_keeps_a_forks_main_apart_from_ours() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let origin = add_bare_origin(&repo, tmp.path()).await;
        git(&repo, &["commit", "--allow-empty", "-m", "fork work"])
            .await
            .unwrap();
        git(&repo, &["push", "origin", "HEAD:refs/pull/129/head"])
            .await
            .unwrap();
        git(&repo, &["reset", "--hard", "origin/main"])
            .await
            .unwrap();
        let ours = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        let theirs = git(&origin, &["rev-parse", "refs/pull/129/head"])
            .await
            .unwrap();
        assert_ne!(ours.trim(), theirs.trim());

        let wt = add_pr_worktree(&repo, 129, "someone/main").await.unwrap();
        assert_eq!(wt, worktree_dir(&repo, "someone/main"));
        assert!(wt.ends_with("someone-main"), "{}", wt.display());
        let branch = git(&wt, &["branch", "--show-current"]).await.unwrap();
        assert_eq!(branch.trim(), "someone/main");
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head.trim(), theirs.trim(), "the contributor's commit");
        let root = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(root.trim(), ours.trim(), "the root is where it was");
        let root_branch = git(&repo, &["branch", "--show-current"]).await.unwrap();
        assert_eq!(root_branch.trim(), "main");

        // The contributor pushes again, on top of their first commit:
        // `git pull` in the checkout follows.
        git(&repo, &["reset", "--hard", theirs.trim()])
            .await
            .unwrap();
        git(&repo, &["commit", "--allow-empty", "-m", "more fork work"])
            .await
            .unwrap();
        git(&repo, &["push", "-f", "origin", "HEAD:refs/pull/129/head"])
            .await
            .unwrap();
        git(&repo, &["reset", "--hard", "origin/main"])
            .await
            .unwrap();
        let newer = git(&origin, &["rev-parse", "refs/pull/129/head"])
            .await
            .unwrap();
        git(&wt, &["pull", "--ff-only"]).await.unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head.trim(), newer.trim());
    }

    /// No `origin`, no default base: the branch starts at HEAD, as before.
    #[tokio::test]
    async fn default_base_is_none_without_an_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        assert_eq!(default_base(&repo).await, None);
        let wt = add_worktree_off_default(&repo, "feat").await.unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        let root = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head, root);
    }

    /// Offline (here: an origin that does not exist) the fetch fails and
    /// the branch starts at HEAD rather than not at all.
    #[tokio::test]
    async fn default_base_falls_back_to_head_when_the_fetch_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let gone = tmp.path().join("gone.git");
        git(&repo, &["remote", "add", "origin", gone.to_str().unwrap()])
            .await
            .unwrap();
        assert_eq!(default_base(&repo).await, None);
        let wt = add_worktree_off_default(&repo, "feat").await.unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        let root = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head, root);
    }

    /// The checkout is a commit behind `origin/main` and has not fetched
    /// since: a worktree nobody named a base for still starts at what
    /// origin has right now, and its branch does not track `origin/main`.
    #[tokio::test]
    async fn a_worktree_off_the_default_base_starts_at_the_fetched_origin_head() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let origin = add_bare_origin(&repo, tmp.path()).await;
        let landed = land_on_origin(tmp.path(), &origin).await;
        let local = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        assert_ne!(landed, local, "the checkout is behind origin");
        // `git remote add` + a push leave no origin/HEAD symref behind;
        // resolving it is default_base's job, not the user's.
        assert!(
            git(&repo, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"])
                .await
                .is_err()
        );

        assert_eq!(default_base(&repo).await.as_deref(), Some("origin/main"));
        let wt = add_worktree_off_default(&repo, "feat").await.unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head, landed, "starts at origin's main, not the checkout's");
        assert!(
            git(&wt, &["rev-parse", "--abbrev-ref", "feat@{upstream}"])
                .await
                .is_err(),
            "a new branch must not track origin/main"
        );
    }

    /// Nobody named a base and origin has a `dev`: the worktree starts
    /// there though origin's default is `main`, untracked, and a spare's
    /// look names the same ref, fetching or not.
    #[tokio::test]
    async fn auto_starts_at_origins_dev_when_it_has_one() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        add_bare_origin(&repo, tmp.path()).await;
        git(&repo, &["checkout", "-b", "dev"]).await.unwrap();
        git(&repo, &["commit", "--allow-empty", "-m", "on dev"])
            .await
            .unwrap();
        let dev = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        git(&repo, &["push", "origin", "dev"]).await.unwrap();
        git(&repo, &["checkout", "main"]).await.unwrap();

        for fetch in [true, false] {
            assert_eq!(
                new_worktree_base(&repo, None, fetch).await.as_deref(),
                Some("origin/dev")
            );
        }
        assert_eq!(
            new_worktree_base(&repo, Some("main"), true)
                .await
                .as_deref(),
            Some("origin/main"),
            "a branch that was set still wins"
        );
        let wt = add_worktree_off_default(&repo, "feat").await.unwrap();
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]).await.unwrap(), dev);
        assert!(
            git(&wt, &["rev-parse", "--abbrev-ref", "feat@{upstream}"])
                .await
                .is_err(),
            "a new branch must not track origin/dev"
        );
    }

    /// `--base main` with the checkout's `main` a commit behind origin's:
    /// the branch starts at origin's main, never the local branch of that
    /// name, and does not track it.
    #[tokio::test]
    async fn a_named_branch_base_means_origins_copy_not_the_local_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let origin = add_bare_origin(&repo, tmp.path()).await;
        let landed = land_on_origin(tmp.path(), &origin).await;
        let local_main = git(&repo, &["rev-parse", "main"]).await.unwrap();
        assert_ne!(landed, local_main, "the local main is behind origin's");

        let wt = add_worktree_off_ref(&repo, "feat", "main").await.unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(
            head, landed,
            "starts at origin's main, not the local branch"
        );
        assert!(
            git(&wt, &["rev-parse", "--abbrev-ref", "feat@{upstream}"])
                .await
                .is_err(),
            "a new branch must not track origin/main"
        );
        // The checkout's own main is untouched.
        let after = git(&repo, &["rev-parse", "main"]).await.unwrap();
        assert_eq!(after, local_main);
    }

    /// A base origin has no branch for is used as named: a tag here, and
    /// `HEAD`, which means this checkout's HEAD even though the fetched
    /// `origin/HEAD` exists.
    #[tokio::test]
    async fn a_named_base_origin_has_no_branch_for_is_used_as_named() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let origin = add_bare_origin(&repo, tmp.path()).await;
        git(&repo, &["remote", "set-head", "origin", "--auto"])
            .await
            .unwrap();
        let tagged = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        git(&repo, &["tag", "v1"]).await.unwrap();
        // The checkout moves on locally; origin moves on separately.
        git(&repo, &["commit", "--allow-empty", "-m", "local only"])
            .await
            .unwrap();
        let local_head = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        let landed = land_on_origin(tmp.path(), &origin).await;

        let wt = add_worktree_off_ref(&repo, "hotfix", "v1").await.unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head, tagged, "a tag is used as named");

        let wt = add_worktree_off_ref(&repo, "spike", "HEAD").await.unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head, local_head, "HEAD is this checkout's, not origin's");
        assert_ne!(head, landed);
    }

    /// A project's **Base branch** says `main` while the checkout's
    /// `main` is a commit behind origin's: the branch starts at origin's
    /// main, untracked — the same answer `--base main` gives.
    #[tokio::test]
    async fn a_configured_base_means_origins_copy_not_the_local_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let origin = add_bare_origin(&repo, tmp.path()).await;
        let landed = land_on_origin(tmp.path(), &origin).await;
        let local_main = git(&repo, &["rev-parse", "main"]).await.unwrap();
        assert_ne!(landed, local_main, "the local main is behind origin's");

        let wt = add_worktree_off_configured(&repo, "feat", "main")
            .await
            .unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head, landed, "starts at origin's main");
        assert!(
            git(&wt, &["rev-parse", "--abbrev-ref", "feat@{upstream}"])
                .await
                .is_err(),
            "a new branch must not track origin/main"
        );
    }

    /// A configured branch origin lacks but the checkout has — a repo with
    /// no origin at all, here — is used as named, from wherever the local
    /// branch points, not from HEAD.
    #[tokio::test]
    async fn a_configured_base_origin_lacks_uses_the_local_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let master = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        git(&repo, &["branch", "master"]).await.unwrap();
        // HEAD moves on along main; master stays where it was.
        git(&repo, &["commit", "--allow-empty", "-m", "later on main"])
            .await
            .unwrap();
        let head_now = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        assert_ne!(master, head_now);

        let wt = add_worktree_off_configured(&repo, "feat", "master")
            .await
            .unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head, master, "starts at the local master, not HEAD");
    }

    /// A configured branch this repo has nowhere — the setting is global,
    /// the repo uses `main` — falls back to the fetched `origin/HEAD`
    /// rather than failing the worktree.
    #[tokio::test]
    async fn a_configured_base_the_repo_lacks_falls_back_to_origin_head() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let origin = add_bare_origin(&repo, tmp.path()).await;
        let landed = land_on_origin(tmp.path(), &origin).await;
        let local = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        assert_ne!(landed, local, "the checkout is behind origin");

        let wt = add_worktree_off_configured(&repo, "feat", "master")
            .await
            .unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head, landed, "origin's default branch, freshly fetched");
        assert!(
            git(&wt, &["rev-parse", "--abbrev-ref", "feat@{upstream}"])
                .await
                .is_err(),
            "the fallback is untracked like every default-base worktree"
        );
        // And a tag of that name is not a branch: still the fallback.
        git(&repo, &["tag", "release"]).await.unwrap();
        let wt = add_worktree_off_configured(&repo, "feat2", "release")
            .await
            .unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(head, landed, "a tag sharing the name is not the branch");
    }

    #[tokio::test]
    async fn remove_worktree_survives_manual_rm_rf() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let wt = add_worktree(&repo, "feature", None).await.unwrap();

        // Simulate the user deleting the checkout by hand.
        std::fs::remove_dir_all(&wt).unwrap();

        remove_worktree(&repo, &wt, false).await.unwrap();
        // The stale registration should be pruned from git's list too.
        let entries = list_worktrees(&repo).await.unwrap();
        assert!(entries.iter().all(|e| e.path != wt));
    }

    #[tokio::test]
    async fn remove_worktree_ok_when_already_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let wt = add_worktree(&repo, "feature", None).await.unwrap();
        std::fs::remove_dir_all(&wt).unwrap();
        git(&repo, &["worktree", "prune"]).await.unwrap();

        // Path gone AND git no longer knows it — still not an error.
        remove_worktree(&repo, &wt, false).await.unwrap();
    }

    #[tokio::test]
    async fn remove_worktree_unlocks_session_locked_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let wt = add_worktree(&repo, "feature", None).await.unwrap();
        let wt_str = wt.to_string_lossy().into_owned();
        git(
            &repo,
            &[
                "worktree",
                "lock",
                "--reason",
                "claude session menu-enable-level",
                &wt_str,
            ],
        )
        .await
        .unwrap();

        remove_worktree(&repo, &wt, false).await.unwrap();
        let entries = list_worktrees(&repo).await.unwrap();
        assert!(entries.iter().all(|e| e.path != wt));
    }

    #[tokio::test]
    async fn remove_worktree_still_fails_on_dirty_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo).await;
        let wt = add_worktree(&repo, "feature", None).await.unwrap();
        std::fs::write(wt.join("untracked.txt"), "dirty").unwrap();

        assert!(remove_worktree(&repo, &wt, false).await.is_err());
        remove_worktree(&repo, &wt, true).await.unwrap();
    }
}
