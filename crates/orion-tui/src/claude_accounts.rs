//! CLAUDE ACCOUNTS in the TUI: who each one is signed in as, the names it
//! goes by, and the verbs that change it — add one by its email, sign it
//! in, give it a nickname, remove it.
//!
//! An account is a registry row that runs Claude in a config dir of its
//! own ([`HarnessDescriptor::is_claude_account`]): built-in Claude — the
//! DEFAULT ACCOUNT — or a `claude_accounts` entry, its sessions Claude's
//! with the account's id beside.
//! It goes by the email Claude Code records it signed in as, `a@b.co`,
//! with its nickname after it when it has one, `a@b.co (Work)`; a lone
//! account says which program it is, `Claude (a@b.co)` ([`label`]). A
//! card, a list row, the quick prompt and a preset — short of room — say
//! the nickname, else the email, and only on a machine with more than one
//! account, where `claude` would not say which ([`short_name`]). The
//! nickname is the user's ([`rename`]): its `harnesses.<id>.label`, beside
//! its model and effort. The id and the dir are made from the email it is
//! added with ([`add`]) and never change, whoever signs in later —
//! sessions point back at the id, and the login lives in the dir.
//!
//! Removing an account signs it out and leaves its dir, history and all,
//! where it was, with the email it was signed in as noted inside
//! ([`EMAIL_NOTE`]): adding that email again takes the dir and the id
//! back, and the sessions on it resume.
//!
//! The record is `.claude.json` (`orion_core::claude_account`), and it
//! can run to megabytes — Claude Code rewrites it as sessions run. So it
//! is never read on the loop: [`request_refresh`] stats every account's
//! record on the blocking pool, re-reads only the ones whose size or
//! mtime moved, and wakes the loop when a name changed; a frame only
//! looks the answer up. Sign-in and sign-out are Claude Code's own `claude
//! auth login` / `claude auth logout`, run in the editor modal's PTY with
//! the account's `CLAUDE_CONFIG_DIR` ([`login_command`], [`run`]), and
//! their exit asks for a fresh read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use orion_core::claude_account::{ClaudeAccount, Record};
use orion_core::harness::HarnessDescriptor;
use orion_core::AgentKind;

use crate::app::App;
use crate::config::Config;
use crate::paths_util::Places;

/// What the default account's config dir shares with a new account, as
/// symlinks: its instructions, settings, skills, agents, commands,
/// plugins and keybindings — never its login (`.claude.json`, the
/// credentials), its transcripts (`projects`), history, sessions or
/// caches, which are what make it a different account.
pub const SHARED_SETUP: &[&str] = &[
    "CLAUDE.md",
    "settings.json",
    "skills",
    "agents",
    "commands",
    "plugins",
    "keybindings.json",
];

/// The file in an account's config dir that holds the email it was added
/// or last removed with: what [`add`] knows the dir by when it is signed
/// out, and what the prompt that signs it in starts with.
const EMAIL_NOTE: &str = ".orion-email";

/// How often the loop's slow beat re-reads the records unasked, to catch
/// a `/login` typed in a session's own pane — and only while somebody is
/// looking (`App::idle`): a rename can wait for them. Anything orion does
/// itself — a sign-in, an add — asks at once.
const POLL: Duration = Duration::from_secs(30);

// ---- who each account is signed in as ----

/// What an account's record says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignIn {
    /// Signed in as this email.
    As(String),
    /// No account in the record: never signed in, or signed out since.
    Out,
}

/// The file a record was last read from, and its inode, size and mtime
/// then — the inode for a save that renames a fresh file into place.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    file: PathBuf,
    inode: u64,
    modified: Option<SystemTime>,
    len: u64,
}

/// One record's last reading. `stamp` None: there was no file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Known {
    stamp: Option<Stamp>,
    state: SignIn,
}

/// Process-wide in the app, where reads run on the blocking pool and
/// frames on the loop; per thread under test, so one test's accounts
/// never name another test's cards.
#[cfg(not(test))]
mod store {
    use super::*;
    use std::sync::Mutex;

    static KNOWN: Mutex<BTreeMap<PathBuf, Known>> = Mutex::new(BTreeMap::new());
    static SHORT: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
    static TAGS: Mutex<BTreeMap<String, AccountTag>> = Mutex::new(BTreeMap::new());

    pub(super) fn known<T>(f: impl FnOnce(&mut BTreeMap<PathBuf, Known>) -> T) -> T {
        f(&mut KNOWN.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(super) fn short<T>(f: impl FnOnce(&mut BTreeMap<String, String>) -> T) -> T {
        f(&mut SHORT.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(super) fn tags<T>(f: impl FnOnce(&mut BTreeMap<String, AccountTag>) -> T) -> T {
        f(&mut TAGS.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[cfg(test)]
mod store {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static KNOWN: RefCell<BTreeMap<PathBuf, Known>> = const { RefCell::new(BTreeMap::new()) };
        static SHORT: RefCell<BTreeMap<String, String>> = const { RefCell::new(BTreeMap::new()) };
        static TAGS: RefCell<BTreeMap<String, AccountTag>> = const { RefCell::new(BTreeMap::new()) };
    }

    pub(super) fn known<T>(f: impl FnOnce(&mut BTreeMap<PathBuf, Known>) -> T) -> T {
        KNOWN.with(|cell| f(&mut cell.borrow_mut()))
    }

    pub(super) fn short<T>(f: impl FnOnce(&mut BTreeMap<String, String>) -> T) -> T {
        SHORT.with(|cell| f(&mut cell.borrow_mut()))
    }

    pub(super) fn tags<T>(f: impl FnOnce(&mut BTreeMap<String, AccountTag>) -> T) -> T {
        TAGS.with(|cell| f(&mut cell.borrow_mut()))
    }
}

/// Who `record` was signed in as at the last read; None before the first
/// read has landed. Never touches the disk.
pub fn state_of(record: &Record) -> Option<SignIn> {
    store::known(|known| known.get(&record.file).map(|k| k.state.clone()))
}

/// Re-read every record in `records` whose file changed since the last
/// read — a stat each, and a parse of the ones that moved. True when what
/// one says changed. A record that can't be read just now (half written
/// by a Claude Code saving it) keeps what it said, and is read again on
/// the next pass.
pub fn refresh(records: &[Record]) -> bool {
    let mut changed = false;
    for record in records {
        let previous = store::known(|known| known.get(&record.file).cloned());
        let Some(now) = read(record, previous.as_ref()) else {
            continue;
        };
        if previous.as_ref() != Some(&now) {
            changed |= previous.map(|p| p.state).as_ref() != Some(&now.state);
            store::known(|known| known.insert(record.file.clone(), now));
        }
    }
    changed
}

/// One record's reading, or None to keep the last: it is unchanged, or
/// unreadable just now.
fn read(record: &Record, previous: Option<&Known>) -> Option<Known> {
    let file = record.current();
    let meta = match std::fs::metadata(file) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Some(Known {
                stamp: None,
                state: SignIn::Out,
            });
        }
        Err(_) => return None,
    };
    let stamp = Stamp {
        file: file.to_path_buf(),
        inode: std::os::unix::fs::MetadataExt::ino(&meta),
        modified: meta.modified().ok(),
        len: meta.len(),
    };
    if previous.is_some_and(|p| p.stamp.as_ref() == Some(&stamp)) {
        return None;
    }
    match orion_core::claude_account::read_email(file) {
        Ok(email) => Some(Known {
            stamp: Some(stamp),
            state: email.map_or(SignIn::Out, SignIn::As),
        }),
        // Not the error: serde's message can quote the file's values.
        Err(_) => {
            tracing::debug!(file = %file.display(), "Claude account record unreadable; read again next pass");
            None
        }
    }
}

/// Read every account the config names (off the loop in the app), and
/// what the cards call each one. True when anything an account shows
/// changed. Under test, only against a pinned config — never the
/// developer's own accounts.
pub fn refresh_now() -> bool {
    #[cfg(test)]
    if !crate::config::config_pinned() {
        return false;
    }
    let cfg = Config::cached();
    let all = cfg.raw_harness_registry();
    let accounts: Vec<(String, Option<String>, Record)> = all
        .iter()
        .filter_map(|entry| Some((entry.id.clone(), name_of(entry), record_of(entry)?)))
        .collect();
    let records: Vec<Record> = accounts.iter().map(|(_, _, r)| r.clone()).collect();
    let mut changed = refresh(&records);
    // A nickname wins; else the email; else the id, as ever.
    let names: BTreeMap<String, String> = if accounts.len() > 1 {
        accounts
            .iter()
            .filter_map(|(id, name, record)| {
                let short = name.clone().or_else(|| match state_of(record)? {
                    SignIn::As(email) => Some(email),
                    SignIn::Out => None,
                })?;
                Some((id.clone(), short))
            })
            .collect()
    } else {
        BTreeMap::new()
    };
    store::short(|short| {
        if *short != names {
            *short = names;
            changed = true;
        }
    });
    let tags = if accounts.len() > 1 {
        let seeds: Vec<(String, String)> = accounts
            .iter()
            .map(|(id, name, record)| {
                let email = match state_of(record) {
                    Some(SignIn::As(email)) => Some(email),
                    _ => None,
                };
                (id.clone(), tag_seed(name.as_deref(), email.as_deref(), id))
            })
            .collect();
        account_tags(&seeds, &cfg.account_tags)
    } else {
        BTreeMap::new()
    };
    store::tags(|known| {
        if *known != tags {
            *known = tags;
            changed = true;
        }
    });
    changed
}

/// Ask for the records to be read again: on the blocking pool when the
/// loop is running, the answer landing through `app.accounts_tx`
/// ([`land_refresh`]); inline in a unit test, which has no loop. `force`
/// skips the slow beat's [`POLL`] spacing — for a sign-in that just
/// ended, an account just added. One read runs at a time
/// (`App::accounts_reads`): the beat skips while one runs, and a forced
/// read asked meanwhile is owed — it runs once the running one lands, so
/// it sees what changed after that one had read past it, and the two
/// never write the record store at once.
pub fn request_refresh(app: &mut App, force: bool) {
    if !force && app.accounts_polled.is_some_and(|at| at.elapsed() < POLL) {
        return;
    }
    let now = Instant::now();
    app.accounts_polled = Some(now);
    match app.accounts_tx.clone() {
        Some(tx) => {
            let ticket = if force {
                app.accounts_reads.begin_fresh((), now)
            } else {
                app.accounts_reads.begin((), now)
            };
            let Some(ticket) = ticket else {
                return;
            };
            tokio::task::spawn_blocking(move || {
                let changed = refresh_now();
                let _ = tx.send((ticket, changed));
            });
        }
        None => {
            if refresh_now() {
                app.dirty = true;
            }
        }
    }
}

/// A read off the loop finished: a changed name redraws, and a forced read
/// asked while it ran starts now.
pub fn land_refresh(app: &mut App, ticket: crate::fetch::Ticket<()>, changed: bool) {
    let Some(landed) = app.accounts_reads.land(&ticket) else {
        return;
    };
    if changed {
        app.dirty = true;
    }
    if landed.owed {
        request_refresh(app, true);
    }
}

// ---- where things are ----

/// Where Claude Code records who `entry` is signed in as, when it is a
/// Claude account: its pinned dir's record, or the default account's.
pub fn record_of(entry: &HarnessDescriptor) -> Option<Record> {
    if !entry.is_claude_account() {
        return None;
    }
    match entry.pinned_claude_config_dir() {
        Some(dir) => Record::of(Some(&dir)),
        None => Places::of_this_machine().claude_record,
    }
}

/// The config dir `entry` runs in, when it is a Claude account.
pub fn dir_of(entry: &HarnessDescriptor) -> Option<PathBuf> {
    if !entry.is_claude_account() {
        return None;
    }
    entry
        .pinned_claude_config_dir()
        .or_else(|| Places::of_this_machine().claude)
}

/// `path` as a person writes it: `~/.claude-2` under the home dir.
pub fn tilde(path: &Path) -> String {
    crate::paths_util::tilde(path, Places::of_this_machine().home.as_deref())
}

// ---- the names an account goes by ----

/// What an account is called with neither an email nor a nickname, and
/// what a lone account's email is said to be: built-in Claude's label.
pub const DEFAULT_NAME: &str = "Claude";

/// `entry`'s nickname, when the user gave it one: its `harnesses` label.
/// Read off a raw registry row ([`Config::raw_harness_registry`]), not one
/// [`label`] already named.
pub fn name_of(entry: &HarnessDescriptor) -> Option<String> {
    let label = entry.label.trim();
    (!label.is_empty() && label != DEFAULT_NAME).then(|| label.to_string())
}

/// The name a Claude account goes by wherever it is listed: the email it
/// is signed in as, with its nickname (`nickname`, its label) after it —
/// `a@b.co (Work)` — or, for the only account there is (`lone`), before
/// it the program it is, `Claude (a@b.co)`. Signed out it is `Work (not
/// signed in)`, and the nickname or `Claude` alone until the first read
/// lands. A nickname that already holds the email is not given it twice.
pub fn label(nickname: &str, record: &Record, lone: bool) -> String {
    let nickname = nickname.trim();
    let named = !nickname.is_empty() && nickname != DEFAULT_NAME;
    let base = if named { nickname } else { DEFAULT_NAME };
    match state_of(record) {
        Some(SignIn::As(email)) if base.to_lowercase().contains(&email.to_lowercase()) => {
            base.to_string()
        }
        Some(SignIn::As(email)) if named => format!("{email} ({base})"),
        Some(SignIn::As(email)) if lone => format!("{base} ({email})"),
        Some(SignIn::As(email)) => email,
        Some(SignIn::Out) => format!("{base} (not signed in)"),
        None => base.to_string(),
    }
}

/// What a card, a list row, the quick prompt and a preset call a session's
/// harness when it is a Claude account on a machine with more than one:
/// its nickname when it has one, else the email it is signed in as. None
/// everywhere else — one account, a signed-out one with neither, any other
/// harness — and the caller says the harness id as it always has. Read
/// off the last refresh, so a grid never opens the config to ask; a
/// rename asks for one at once.
pub fn short_name(kind: AgentKind, custom: Option<&str>) -> Option<String> {
    let id = orion_core::harness::registry_id(kind, custom);
    store::short(|short| short.get(id).cloned())
}

// ---- the ACCOUNT CHIP: the letter a row wears for its account ----

/// What a session row wears after its status dot to say which Claude
/// account it runs on, on a machine with more than one account: one
/// letter — or the glyph the user picked — in a chip filled with the
/// account's tint. Fixed width, so a column of them lines up and the
/// names beside them never move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountTag {
    /// What the chip shows: a capital letter, or the `icon` set for it.
    pub mark: String,
    /// An index into [`crate::theme::ACCOUNT_TINTS`].
    pub tint: usize,
}

impl AccountTag {
    pub fn color(&self) -> ratatui::style::Color {
        let tints = crate::theme::ACCOUNT_TINTS;
        tints[self.tint % tints.len()]
    }
}

/// What one account's tag is made from: the letters of its name, else of
/// its email's local part, else of its id — lowercase, letters and digits
/// only. `Work Laptop` → `wl…` (each word's first letter first), `Ops` →
/// `ops`, `alex.kidd@x.io` → `alexkidd`.
fn tag_seed(name: Option<&str>, email: Option<&str>, id: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    if let Some(name) = name {
        let words: Vec<String> = name
            .split_whitespace()
            .map(clean)
            .filter(|w| !w.is_empty())
            .collect();
        if words.len() > 1 {
            let initials: String = words.iter().filter_map(|w| w.chars().next()).collect();
            return initials + &words.concat();
        }
        if let Some(word) = words.into_iter().next() {
            return word;
        }
    }
    if let Some(local) = email.and_then(|e| e.split('@').next()) {
        let local = clean(local);
        if !local.is_empty() {
            return local;
        }
    }
    clean(id)
}

/// Every account's tag, from the seeds in registry order (the default
/// account first, so it keeps the first tint): the seed's first letter,
/// or — when an account earlier in the list already has it — the next
/// letter of the seed no account has, then a digit. What the user set in
/// `account_tags` wins, as written: its `icon`, else the first letter of
/// the older two-letter `tag`.
fn account_tags(
    seeds: &[(String, String)],
    overrides: &BTreeMap<String, crate::config::AccountTagOverride>,
) -> BTreeMap<String, AccountTag> {
    let mut taken: Vec<String> = overrides.values().filter_map(set_mark).collect();
    let mut out = BTreeMap::new();
    for (index, (id, seed)) in seeds.iter().enumerate() {
        let custom = overrides.get(id);
        let mark = match custom.and_then(set_mark) {
            Some(mark) => mark,
            None => {
                let picked = pick_mark(seed, &taken);
                taken.push(picked.clone());
                picked
            }
        };
        let tint = custom.and_then(|o| o.tint).unwrap_or(index);
        out.insert(id.clone(), AccountTag { mark, tint });
    }
    out
}

/// The mark an `account_tags` entry sets: its `icon`, else its `tag`'s
/// first letter. None when it sets neither.
fn set_mark(custom: &crate::config::AccountTagOverride) -> Option<String> {
    custom.icon.as_deref().and_then(fit_mark).or_else(|| {
        custom
            .tag
            .as_deref()
            .and_then(fit_mark)
            .map(|m| m.to_uppercase())
    })
}

/// The first character of `typed` a chip can hold — one or two cells
/// wide, so the chip keeps its width — or None.
pub fn fit_mark(typed: &str) -> Option<String> {
    use unicode_width::UnicodeWidthChar;
    typed
        .trim()
        .chars()
        .find(|c| matches!(c.width(), Some(1 | 2)))
        .map(String::from)
}

/// The first letter of `seed` no tag in `taken` has, as a capital, then
/// a digit.
fn pick_mark(seed: &str, taken: &[String]) -> String {
    let candidates = seed
        .chars()
        .flat_map(char::to_uppercase)
        .map(String::from)
        .chain(('2'..='9').map(String::from));
    let mut first = None;
    for candidate in candidates {
        first.get_or_insert_with(|| candidate.clone());
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    first.unwrap_or_else(|| "?".into())
}

/// The tag for a session's harness: an [`AccountTag`] when it runs on a
/// Claude account on a machine with more than one, None everywhere else
/// — one account, any other harness — and the row keeps its width.
pub fn account_tag(kind: AgentKind, custom: Option<&str>) -> Option<AccountTag> {
    tag_of(orion_core::harness::registry_id(kind, custom))
}

/// [`account_tag`] by the account's registry id.
pub fn tag_of(id: &str) -> Option<AccountTag> {
    store::tags(|tags| tags.get(id.trim()).cloned())
}

/// Whether any account has a tag: a machine with more than one.
pub fn any_tags() -> bool {
    store::tags(|tags| !tags.is_empty())
}

/// Cells the widest account mark takes: 1 for a letter, 2 for most icons;
/// 0 with no tags at all. What the grid's ACCOUNT MARK column is sized by.
pub fn widest_mark() -> usize {
    use unicode_width::UnicodeWidthStr;
    store::tags(|tags| tags.values().map(|t| t.mark.width()).max().unwrap_or(0))
}

/// The sessions that run on extra account `id`, archived ones too: what
/// a removal strands. Each stops resuming until the account is back.
pub fn sessions_on<'a>(agents: &'a [orion_core::Agent], id: &str) -> Vec<&'a orion_core::Agent> {
    agents
        .iter()
        .filter(|a| {
            a.custom_harness.is_some()
                && orion_core::harness::registry_id(a.kind, a.custom_harness.as_deref()) == id
        })
        .collect()
}

/// What the remove dialog says of the sessions [`sessions_on`] finds:
/// how many, the first few by name, and that **Continue on** (`how`)
/// carries each to another account first — to `same`, one signed in as
/// the same email, when there is one: same login, nothing lost. Empty
/// when nothing runs on it.
pub fn stranded_note(names: &[String], how: &str, same: Option<&str>) -> String {
    const SHOWN: usize = 3;
    if names.is_empty() {
        return String::new();
    }
    let mut listed: Vec<String> = names.iter().take(SHOWN).cloned().collect();
    if names.len() > SHOWN {
        listed.push(format!("{} more", names.len() - SHOWN));
    }
    let count = match names.len() {
        1 => "1 session runs".to_string(),
        n => format!("{n} sessions run"),
    };
    let to = same.map_or_else(
        || "another account".to_string(),
        |label| format!("{label} — the same login"),
    );
    format!(
        "{count} on it — {} — and can't go on without it.\n{how} moves each to {to} first.",
        and_list(&listed)
    )
}

/// The email `entry` is signed in as, when it is a Claude account and the
/// last read says so.
pub fn email_of(entry: &HarnessDescriptor) -> Option<String> {
    match state_of(&record_of(entry)?)? {
        SignIn::As(email) => Some(email),
        SignIn::Out => None,
    }
}

/// Accounts signed in as one email — the trap a browser sign-in sets,
/// since claude.ai approves whichever account the browser is signed in to:
/// each email two or more accounts share, with those accounts' dirs, in
/// `entries` order.
pub fn same_account_groups(entries: &[HarnessDescriptor]) -> Vec<(String, Vec<String>)> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for entry in entries {
        let (Some(email), Some(dir)) = (email_of(entry), dir_of(entry)) else {
            continue;
        };
        let dir = tilde(&dir);
        match groups
            .iter_mut()
            .find(|(seen, _)| seen.eq_ignore_ascii_case(&email))
        {
            Some((_, dirs)) => dirs.push(dir),
            None => groups.push((email, vec![dir])),
        }
    }
    groups.retain(|(_, dirs)| dirs.len() > 1);
    groups
}

/// The same-account warning, worded for where the accounts are listed —
/// the settings overlay, the wizard — and short enough a line for both:
/// which dirs share an email, what that costs, and how to fix it.
pub fn same_account_warning(email: &str, dirs: &[String]) -> Vec<String> {
    let fix = [
        "  it in again, in a private browser window: sign in there as",
        "  the other account, or type its email (claude auth login --email).",
    ];
    let mut lines = vec![
        format!("⚠ {} are signed in as one account,", and_list(dirs)),
        format!("  {email}: one subscription, one limit. Enter on one signs"),
    ];
    lines.extend(fix.map(String::from));
    lines
}

/// `a`, `a and b`, `a, b and c`.
fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

// ---- signing in and out ----

/// One `claude auth …` run for an account, as the modal spawns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthCommand {
    pub program: String,
    pub args: Vec<String>,
    /// The account's own environment — its `CLAUDE_CONFIG_DIR` — on top
    /// of orion's.
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    /// The modal's title.
    pub title: String,
}

impl AuthCommand {
    /// `script`, run by `sh` in the home folder.
    pub fn script(title: &str, script: String) -> Self {
        Self {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script],
            env: Vec::new(),
            cwd: orion_core::env::home_dir().unwrap_or_else(|| PathBuf::from("/")),
            title: title.into(),
        }
    }
}

/// `claude auth login` for `entry`, in its config dir: Claude Code's own
/// browser sign-in, with `--email` filling the login page when one is
/// given, and on a Mac that page opening in a private window
/// ([`private_browser`]). The CLI is the account's own program, so a
/// `harnesses` override of Claude's reaches the sign-in too.
pub fn login_command(entry: &HarnessDescriptor, email: Option<&str>) -> AuthCommand {
    let mut args = vec!["auth".to_string(), "login".to_string()];
    if let Some(email) = email.map(str::trim).filter(|e| !e.is_empty()) {
        args.extend(["--email".to_string(), email.to_string()]);
    }
    let mut command = auth_command(entry, args, "Sign in");
    if let Some(browser) = private_browser() {
        command
            .env
            .push(("BROWSER".into(), browser.display().to_string()));
    }
    command
}

/// `claude auth logout` for `entry`, in its config dir.
pub fn logout_command(entry: &HarnessDescriptor) -> AuthCommand {
    auth_command(
        entry,
        vec!["auth".to_string(), "logout".to_string()],
        "Sign out",
    )
}

fn auth_command(entry: &HarnessDescriptor, args: Vec<String>, verb: &str) -> AuthCommand {
    let places = Places::of_this_machine();
    let dir = dir_of(entry);
    let cwd = dir
        .clone()
        .filter(|dir| dir.is_dir())
        .or(places.home)
        .unwrap_or_else(|| PathBuf::from("/"));
    let shown = dir.map_or_else(|| entry.display_label().to_string(), |d| tilde(&d));
    AuthCommand {
        program: entry.program.trim().to_string(),
        args,
        env: entry.launch_env(),
        cwd,
        title: format!("{verb} · {shown}"),
    }
}

/// Browsers that open a private window from the command line, by bundle
/// id, with the flag that does it. Safari has no such flag.
const PRIVATE_BROWSERS: &[(&str, &str)] = &[
    ("com.google.Chrome", "--incognito"),
    ("org.mozilla.firefox", "--private-window"),
    ("com.brave.Browser", "--incognito"),
    ("com.microsoft.edgemac", "--inprivate"),
    ("com.vivaldi.Vivaldi", "--incognito"),
    ("org.chromium.Chromium", "--incognito"),
    ("com.operasoftware.Opera", "--private"),
];

/// The program a sign-in names as Claude Code's `BROWSER`:
/// [`private_browser_script`], written to orion's data dir. None when it
/// can't be written — Claude then opens its page the way it always does.
fn private_browser() -> Option<PathBuf> {
    let dir = if cfg!(test) {
        std::env::temp_dir().join("orion-unit-tests-browser")
    } else {
        orion_core::paths::data_dir()
    };
    write_private_browser(&dir).ok()
}

/// Write [`private_browser_script`] into `dir` — only when it has changed
/// — executable, and say where.
fn write_private_browser(dir: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("claude-sign-in-browser");
    let script = private_browser_script();
    if std::fs::read_to_string(&path).ok().as_deref() != Some(script.as_str()) {
        std::fs::create_dir_all(dir)?;
        std::fs::write(&path, &script)?;
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    Ok(path)
}

/// The browser `claude auth login` opens its page with: a script that
/// opens it in a private window, where claude.ai asks who is signing in
/// rather than approving whichever account the browser is already signed
/// in to — the trap [`same_account_groups`] flags. The page's localhost
/// redirect still finishes the sign-in, so there is no code to paste. The
/// default browser goes first when it has a private mode, then
/// [`PRIVATE_BROWSERS`] in order; with none of them installed the page
/// opens as it always did.
fn private_browser_script() -> String {
    let mut script = String::from(
        r#"#!/bin/sh
# Written by orion: the browser `claude auth login` opens (BROWSER). It opens
# Claude's sign-in page in a private window, so claude.ai asks which account
# is signing in rather than approving the one this browser is signed in to.
url=$1
private() { open -nb "$1" --args "$2" "$url" 2>/dev/null; }
default=$(osascript -l JavaScript -e 'ObjC.import("AppKit");
var app = $.NSWorkspace.sharedWorkspace.URLForApplicationToOpenURL($.NSURL.URLWithString("https://claude.ai"));
app.isNil() ? "" : $.NSBundle.bundleWithURL(app).bundleIdentifier.js' 2>/dev/null | tr '[:upper:]' '[:lower:]')
case $default in
"#,
    );
    for (id, flag) in PRIVATE_BROWSERS {
        let lower = id.to_ascii_lowercase();
        script.push_str(&format!("{lower}) private {id} {flag} && exit 0 ;;\n"));
    }
    script.push_str("esac\n");
    for (id, flag) in PRIVATE_BROWSERS {
        script.push_str(&format!("private {id} {flag} && exit 0\n"));
    }
    script.push_str("exec open \"$url\"\n");
    script
}

/// Run `command` in the editor modal, over whatever overlay is up: the
/// user answers the CLI there (a pasted code, a browser hand-off), and its
/// exit closes the modal and re-reads the accounts. False, with the
/// footer saying why, when nothing was spawned. Under test nothing ever
/// is — the command is recorded for the test to read instead, so a run
/// never opens anyone's browser.
pub fn run(app: &mut App, command: AuthCommand) -> bool {
    #[cfg(test)]
    {
        let _ = &app;
        RAN.with(|ran| ran.borrow_mut().push(command));
        true
    }
    #[cfg(not(test))]
    {
        let Some(tx) = app.editor_tx.clone() else {
            return false;
        };
        let (cols, rows) = crate::event_loop::editor_size_guess(app);
        app.editor_generation += 1;
        match crate::editor_term::EditorTerm::spawn_cmd_env(
            &command.program,
            &command.args,
            &command.env,
            &command.cwd,
            command.title,
            cols,
            rows,
            app.editor_generation,
            tx,
        ) {
            Ok(mut term) => {
                term.account_auth = true;
                app.editor = Some(term);
                app.dirty = true;
                true
            }
            Err(msg) => {
                app.flash = Some(crate::flash::Flash::failed(msg));
                false
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static RAN: std::cell::RefCell<Vec<AuthCommand>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The `claude auth` runs [`run`] was asked for on this test's thread,
/// taken.
#[cfg(test)]
pub fn take_ran() -> Vec<AuthCommand> {
    RAN.with(|ran| std::mem::take(&mut *ran.borrow_mut()))
}

/// The modal running `claude auth` closed: read the accounts again now,
/// so the row it was opened from says who it is signed in as.
pub fn auth_closed(app: &mut App) {
    request_refresh(app, true);
}

/// Sign account `id` in: `claude auth login` in the modal, `email`
/// filling Claude's login page when one is given. False when nothing was
/// started — no such account, or a spawn that failed (which flashes why).
pub fn sign_in(app: &mut App, id: &str, email: Option<&str>) -> bool {
    account(id).is_some_and(|entry| run(app, login_command(&entry, email)))
}

/// Sign account `id` out: `claude auth logout` in the modal. The default
/// account's way out, as it can't be removed.
pub fn sign_out(app: &mut App, id: &str) -> bool {
    account(id).is_some_and(|entry| run(app, logout_command(&entry)))
}

/// Sign a removed account out behind the screen (`command`,
/// [`Removed::sign_out`]): it has left the list, so only a logout that
/// failed is worth a word, in the footer. Under test the command is
/// recorded, as [`run`]'s is.
pub fn sign_out_removed(app: &App, command: AuthCommand) {
    #[cfg(test)]
    {
        let _ = app;
        RAN.with(|ran| ran.borrow_mut().push(command));
    }
    #[cfg(not(test))]
    if let Some(jobs) = &app.view_jobs {
        jobs.run_detached(move || {
            let ran = std::process::Command::new(&command.program)
                .args(&command.args)
                .envs(command.env)
                .current_dir(&command.cwd)
                .stdin(std::process::Stdio::null())
                .output();
            // Not its output: it can quote the login.
            let why = match ran {
                Ok(out) if out.status.success() => return None,
                Ok(out) => out.status.to_string(),
                Err(err) => err.to_string(),
            };
            tracing::warn!(%why, "claude auth logout failed for a removed account");
            Some(crate::view_jobs::Answer::Flash(format!(
                "the account is removed, but its login stays on this Mac: `claude auth logout` \
                 failed ({why})"
            )))
        });
    }
}

/// The registry row of Claude account `id`, named as it is listed.
fn account(id: &str) -> Option<HarnessDescriptor> {
    Config::load()
        .harness_registry()
        .into_iter()
        .find(|entry| entry.id == id && entry.is_claude_account())
}

// ---- adding and removing ----

/// A new account, before anything is created: its id, its config dir as
/// the entry stores it, and that dir resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NewAccount {
    id: String,
    config_dir: String,
    dir: PathBuf,
}

/// Where a new account for `email` goes. The dir a removed account left
/// for that email ([`EMAIL_NOTE`]) comes back under its old id, for its
/// sessions; else `a@b.co` makes `claude-a-b-co` in `~/.claude-a-b-co` —
/// adopting a dir already there — with a number after it when that id is
/// another account's or the dir holds somebody else's login. No email is
/// the first `claude-2`, `claude-3`, … free of both.
fn plan_new(cfg: &Config, email: &str) -> Result<NewAccount, String> {
    let Some(home) = Places::of_this_machine().home else {
        return Err("no home directory to put a new account in".into());
    };
    let make = |id: String| {
        let dir = home.join(format!(".{id}"));
        NewAccount {
            config_dir: stored_dir(&home, &dir),
            id,
            dir,
        }
    };
    let free = |new: &NewAccount| !id_taken(cfg, &new.id) && !dir_in_use(cfg, &new.dir);
    let slug = slug(email);
    if slug.is_empty() {
        return Ok((2..)
            .map(|n| make(format!("claude-{n}")))
            .find(|new| free(new) && !new.dir.exists())
            .expect("an unbounded range always finds a free id"));
    }
    if let Some(left) = left_by(&home, email).map(make).filter(free) {
        return Ok(left);
    }
    let base = format!("claude-{slug}");
    Ok(std::iter::once(base.clone())
        .chain((2..).map(|n| format!("{base}-{n}")))
        .map(make)
        .find(|new| {
            free(new) && login_in(&new.dir).is_none_or(|who| who.eq_ignore_ascii_case(email))
        })
        .expect("an unbounded range always finds a free id"))
}

/// The id of the removed account whose dir in `home` is noted as
/// `email`'s, by the dir's name.
fn left_by(home: &Path, email: &str) -> Option<String> {
    let mut ids: Vec<String> = std::fs::read_dir(home)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let id = entry.file_name().to_str()?.strip_prefix('.')?.to_string();
            let made = id.starts_with("claude-") && id == slug(&id);
            (made && noted_email(&entry.path())?.eq_ignore_ascii_case(email)).then_some(id)
        })
        .collect();
    ids.sort();
    ids.into_iter().next()
}

/// The email noted in an account's `dir` ([`EMAIL_NOTE`]).
fn noted_email(dir: &Path) -> Option<String> {
    let email = std::fs::read_to_string(dir.join(EMAIL_NOTE)).ok()?;
    let email = email.trim();
    (!email.is_empty()).then(|| email.to_string())
}

/// Note `email` in an account's `dir`. One that can't be written costs only
/// what it is for, so it is logged and no more.
fn note_email(dir: &Path, email: &str) {
    if let Err(err) = std::fs::write(dir.join(EMAIL_NOTE), format!("{email}\n")) {
        tracing::warn!(%err, "couldn't note the account's email");
    }
}

/// Who `dir` is signed in as, read there and then: an add asks it of a dir
/// no account runs in, which no refresh covers.
fn login_in(dir: &Path) -> Option<String> {
    let record = Record::of(Some(dir))?;
    refresh(std::slice::from_ref(&record));
    match state_of(&record)? {
        SignIn::As(email) => Some(email),
        SignIn::Out => None,
    }
}

/// Whether `id` is spoken for: a registry row, a `claude_accounts` entry
/// (a broken one too) or a `harnesses` key.
fn id_taken(cfg: &Config, id: &str) -> bool {
    cfg.raw_harness_registry()
        .iter()
        .any(|entry| entry.id == id)
        || cfg.claude_accounts.iter().any(|a| a.id.trim() == id)
        || cfg.harnesses.contains_key(id)
}

/// `dir` as a `claude_accounts` entry stores it: `~/.claude-work` under
/// `$HOME`, which keeps the entry true on another machine; whole
/// anywhere else — a test's home is not `$HOME`.
fn stored_dir(home: &Path, dir: &Path) -> String {
    match dir.strip_prefix(home) {
        Ok(rest) if orion_core::env::home_dir().as_deref() == Some(home) => {
            format!("~/{}", rest.display())
        }
        _ => dir.display().to_string(),
    }
}

/// Whether some account runs in `dir` ([`account_dirs`]).
fn dir_in_use(cfg: &Config, dir: &Path) -> bool {
    account_dirs(cfg).iter().any(|have| have == dir)
}

/// Every dir an account runs in: the default one's (its own, or the one
/// its `env` pins) and each one a registry row pins.
fn account_dirs(cfg: &Config) -> Vec<PathBuf> {
    default_dir(cfg)
        .into_iter()
        .chain(
            cfg.raw_harness_registry()
                .iter()
                .filter_map(HarnessDescriptor::pinned_claude_config_dir),
        )
        .collect()
}

/// `name` as an id's tail: lowercase letters and digits, anything else a
/// single hyphen, none at the ends.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// What **Add account** came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Added {
    /// The account to land on: the new one, or the one that was there.
    pub id: String,
    /// The line the screen it was added from shows.
    pub note: String,
    /// Whether it is still to be signed in.
    pub sign_in: bool,
}

/// **Add account**, `email` typed: an account for it, on, sharing the
/// default account's setup, its id and dir orion's to pick
/// ([`plan_new`]). Nothing typed leaves the email to the browser. An email
/// an account is already signed in as, or was added with and never signed
/// in, adds nothing: the answer is that account, switched on.
pub fn add(email: &str) -> Result<Added, String> {
    let email = email.trim();
    if !email.is_empty() && !is_email(email) {
        return Err(format!(
            "`{email}` is no email: type the one you sign in to Claude with, or nothing to \
             choose in the browser"
        ));
    }
    let mut cfg = Config::load();
    if let Some((id, signed_in)) = account_for(&cfg, email) {
        if !cfg.effective_harness_by_id(&id).enabled {
            cfg.cycle_agent_row(&id, crate::config::HarnessField::Enabled, 0);
            cfg.save().map_err(couldnt_save)?;
        }
        let state = if signed_in { "signed in" } else { "added" };
        return Ok(Added {
            id,
            note: format!("{email} is already {state}: it is this account"),
            sign_in: !signed_in,
        });
    }
    let new = plan_new(&cfg, email)?;
    create(cfg, &new, email)
}

/// The account `email` already has, and whether it is signed in: one
/// signed in as it, else a signed-out one it was added for.
fn account_for(cfg: &Config, email: &str) -> Option<(String, bool)> {
    if email.is_empty() {
        return None;
    }
    let accounts: Vec<HarnessDescriptor> = cfg
        .raw_harness_registry()
        .into_iter()
        .filter(HarnessDescriptor::is_claude_account)
        .collect();
    let is = |have: Option<String>| have.is_some_and(|e| e.eq_ignore_ascii_case(email));
    if let Some(entry) = accounts.iter().find(|entry| is(email_of(entry))) {
        return Some((entry.id.clone(), true));
    }
    let id = format!("claude-{}", slug(email));
    accounts
        .iter()
        .find(|entry| {
            email_of(entry).is_none()
                && (entry.id == id || is(dir_of(entry).and_then(|dir| noted_email(&dir))))
        })
        .map(|entry| (entry.id.clone(), false))
}

/// Whether `text` could be an email: something each side of one `@`, and
/// no spaces.
fn is_email(text: &str) -> bool {
    !text.contains(char::is_whitespace)
        && text
            .split_once('@')
            .is_some_and(|(user, host)| !user.is_empty() && !host.is_empty() && !host.contains('@'))
}

/// Make `new`'s config dir (kept as it is when it is already there), share
/// the default account's setup into it, and add it to config.json.
fn create(mut cfg: Config, new: &NewAccount, email: &str) -> Result<Added, String> {
    use std::os::unix::fs::DirBuilderExt;
    let shown = tilde(&new.dir);
    let existed = new.dir.is_dir();
    // Its login lives here (the credentials, on Linux): the user's alone.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&new.dir)
        .map_err(|e| format!("couldn't create {shown}: {e}"))?;
    let from = default_dir(&cfg).filter(|from| from != &new.dir);
    let shared = match &from {
        Some(from) => share_setup(from, &new.dir)
            .map_err(|e| format!("couldn't link the setup into {shown}: {e}"))?,
        None => Vec::new(),
    };
    cfg.claude_accounts.push(ClaudeAccount {
        id: new.id.clone(),
        config_dir: new.config_dir.clone(),
        name: String::new(),
        enabled: true,
    });
    cfg.save().map_err(couldnt_save)?;
    if !email.is_empty() {
        note_email(&new.dir, email);
    }
    let signed_in = existed && login_in(&new.dir).is_some();
    let who = if email.is_empty() { &new.id } else { email };
    let mut note = format!("added {who} in {shown}");
    if existed {
        note.push_str(", which was already on this machine");
        note.push_str(if signed_in {
            ", signed in"
        } else {
            ", its history with it"
        });
    }
    if let (Some(from), false) = (&from, shared.is_empty()) {
        note.push_str(&format!(
            "; it shares {} with {}",
            and_list(
                &shared
                    .iter()
                    .map(|name| name.to_string())
                    .collect::<Vec<_>>()
            ),
            tilde(from)
        ));
    }
    Ok(Added {
        id: new.id.clone(),
        note,
        sign_in: !signed_in,
    })
}

fn couldnt_save(err: std::io::Error) -> String {
    format!("couldn't save settings: {err}")
}

/// What the prompt that signs account `id` in starts with: the email it
/// was added for while nobody is signed in, so a sign-in that was closed
/// is one Enter away. Empty on one that is signed in, where the prompt is
/// for somebody else.
pub fn email_to_sign_in(cfg: &Config, id: &str) -> String {
    let entry = cfg.effective_harness_by_id(id);
    match email_of(&entry) {
        Some(_) => String::new(),
        None => dir_of(&entry)
            .and_then(|dir| noted_email(&dir))
            .unwrap_or_default(),
    }
}

/// What account `id`'s nickname prompt starts with: the one it has
/// ([`name_of`]), empty while it has none.
pub fn current_name(cfg: &Config, id: &str) -> String {
    cfg.raw_harness_registry()
        .iter()
        .find(|entry| entry.id == id && entry.is_claude_account())
        .and_then(name_of)
        .unwrap_or_default()
}

/// Give account `id` the nickname `name` — empty takes it away, back to
/// its email alone. Only the nickname moves: the id its sessions point
/// back at, and the dir its login lives in, stay as they are. Every
/// account keeps it in one place, its `harnesses.<id>.label`, beside its
/// model and effort. The answer is the line the settings overlay shows.
pub fn rename(id: &str, name: &str) -> Result<String, String> {
    let name = name.trim();
    let mut cfg = Config::load();
    let Some(entry) = cfg
        .raw_harness_registry()
        .into_iter()
        .find(|entry| entry.id == id && entry.is_claude_account())
    else {
        return Err(format!("`{id}` is no Claude account to rename"));
    };
    set_name(&mut cfg, id, name);
    cfg.save().map_err(couldnt_save)?;
    let who = email_of(&entry).unwrap_or_else(|| id.to_string());
    Ok(match name {
        "" => format!("{who} has no nickname now"),
        name => format!("{who} is {name} for short now"),
    })
}

/// `c` on an account's row: its ACCOUNT CHIP takes the next tint, written
/// as its `account_tags.<id>.tint` and shown at once. The answer is the
/// line the settings overlay shows.
pub fn cycle_tint(id: &str) -> Result<String, String> {
    let tag = tag_of(id).ok_or_else(no_chip)?;
    let tints = crate::theme::ACCOUNT_TINTS.len();
    let next = (tag.tint % tints + 1) % tints;
    edit_chip(id, |custom| custom.tint = Some(next))?;
    store::tags(|tags| tags.get_mut(id).map(|tag| tag.tint = next));
    Ok(format!("{id}'s chip takes tint {} of {tints}", next + 1))
}

/// `g`'s character typed: account `id`'s ACCOUNT CHIP shows it in place of
/// its letter, written as its `account_tags.<id>.icon` — empty puts the
/// letter orion picks back. The answer is the line the settings overlay
/// shows.
pub fn set_chip_mark(id: &str, typed: &str) -> Result<String, String> {
    tag_of(id).ok_or_else(no_chip)?;
    let icon = match typed.trim() {
        "" => None,
        typed => Some(fit_mark(typed).ok_or("that character can't sit in a chip")?),
    };
    let note = match &icon {
        Some(mark) => format!("{id}'s chip shows {mark}"),
        None => format!("{id}'s chip shows its own letter again"),
    };
    edit_chip(id, |custom| custom.icon = icon)?;
    Ok(note)
}

/// What [`cycle_tint`] and [`set_chip_mark`] say with only one account:
/// there is no chip to change.
fn no_chip() -> String {
    "a chip shows once there are two Claude accounts".into()
}

/// Change account `id`'s `account_tags` entry and save it, an entry left
/// saying nothing going with it. The chips follow at the next read.
fn edit_chip(
    id: &str,
    change: impl FnOnce(&mut crate::config::AccountTagOverride),
) -> Result<(), String> {
    let mut cfg = Config::load();
    let custom = cfg.account_tags.entry(id.to_string()).or_default();
    change(custom);
    if *custom == crate::config::AccountTagOverride::default() {
        cfg.account_tags.remove(id);
    }
    cfg.save().map_err(couldnt_save)
}

/// The character account `id`'s chip was given (`g`), for its prompt.
pub fn chip_icon(cfg: &Config, id: &str) -> String {
    cfg.account_tags
        .get(id)
        .and_then(|custom| custom.icon.clone())
        .unwrap_or_default()
}

/// Account `id`'s nickname as its `harnesses` label; empty takes it away, and
/// an entry that said nothing but the nickname goes with it.
fn set_name(cfg: &mut Config, id: &str, name: &str) {
    let name = name.trim();
    let over = cfg.harnesses.entry(id.to_string()).or_default();
    over.label = (!name.is_empty()).then(|| name.to_string());
    if *over == orion_core::harness::HarnessOverride::default() {
        cfg.harnesses.remove(id);
    }
}

/// The default account's config dir: the one built-in Claude's `env`
/// pins, else Claude Code's own default.
pub fn default_dir(cfg: &Config) -> Option<PathBuf> {
    cfg.raw_harness_registry()
        .iter()
        .find(|entry| entry.id == AgentKind::Claude.as_str())
        .and_then(|claude| claude.pinned_claude_config_dir())
        .or_else(|| Places::of_this_machine().claude)
}

/// Link every [`SHARED_SETUP`] entry `from` holds into `to`, where `to`
/// does not hold it yet: a symlink to the original, so an edit in either
/// account is an edit in both. Nothing already in `to` is replaced, and
/// nothing outside the list is touched. The names linked, in list order.
pub fn share_setup(from: &Path, to: &Path) -> std::io::Result<Vec<&'static str>> {
    let mut linked = Vec::new();
    for name in SHARED_SETUP {
        let source = from.join(name);
        let link = to.join(name);
        if std::fs::symlink_metadata(&source).is_err() || std::fs::symlink_metadata(&link).is_ok() {
            continue;
        }
        std::os::unix::fs::symlink(&source, &link)?;
        linked.push(*name);
    }
    Ok(linked)
}

/// What [`remove`] did, and what is left to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    /// The line the settings overlay shows.
    pub note: String,
    /// The `claude auth logout` that signs it out
    /// ([`sign_out_removed`]). None when nobody was signed in, or another
    /// account runs in the same dir and so on the same login.
    pub sign_out: Option<AuthCommand>,
}

/// Take the `claude_accounts` entry `id` out of config.json — with its
/// `harnesses` deltas, and the ⌘N default when it named it. Its config dir
/// stays, noted with its email for an add of the same one to find.
pub fn remove(id: &str) -> Result<Removed, String> {
    let mut cfg = Config::load();
    let Some(at) = cfg.claude_accounts.iter().position(|a| a.id.trim() == id) else {
        return Err(format!(
            "`{id}` is not in claude_accounts — edit config.json to change it"
        ));
    };
    let entry = cfg.effective_harness_by_id(id);
    let account = cfg.claude_accounts.remove(at);
    cfg.harnesses.remove(id);
    if cfg.quick_prompt_kind.trim() == id {
        cfg.quick_prompt_kind = AgentKind::Claude.as_str().into();
    }
    let dir = account.dir();
    let shown = tilde(&dir);
    let shared = dir_in_use(&cfg, &dir);
    cfg.save().map_err(couldnt_save)?;
    let email = email_of(&entry);
    let who = email.as_deref().unwrap_or(id);
    if shared {
        return Ok(Removed {
            note: format!("removed {who}; another account runs in {shown}, so its login stays"),
            sign_out: None,
        });
    }
    if let Some(email) = &email {
        note_email(&dir, email);
    }
    let out = record_of(&entry).and_then(|record| state_of(&record)) == Some(SignIn::Out);
    Ok(Removed {
        note: format!("removed {who}; {shown} keeps its settings and history"),
        sign_out: (entry.is_claude_account() && !out && dir.is_dir())
            .then(|| logout_command(&entry)),
    })
}

#[cfg(test)]
mod tests {
    use super::{account_tags, fit_mark, tag_seed, AccountTag};
    use crate::config::AccountTagOverride;
    use std::collections::BTreeMap as Map;

    fn tags_of(seeds: &[(&str, &str)], overrides: &Map<String, AccountTagOverride>) -> Vec<String> {
        let seeds: Vec<(String, String)> = seeds
            .iter()
            .map(|(id, seed)| (id.to_string(), seed.to_string()))
            .collect();
        let tags = account_tags(&seeds, overrides);
        seeds.iter().map(|(id, _)| tags[id].mark.clone()).collect()
    }

    #[test]
    fn tag_seeds_come_from_the_name_then_the_email_then_the_id() {
        assert!(tag_seed(Some("Work Laptop"), Some("a@b.co"), "claude-2").starts_with("wl"));
        assert_eq!(tag_seed(Some("Ops"), None, "claude-2"), "ops");
        assert_eq!(tag_seed(None, Some("Rob.Kidd@x.io"), "claude-2"), "robkidd");
        assert_eq!(tag_seed(None, None, "claude-2"), "claude2");
    }

    /// Each account's chip is one capital letter no other account's
    /// has: its seed's first, else a later one, else a digit.
    #[test]
    fn marks_never_collide_and_are_one_letter() {
        let tags = tags_of(
            &[
                ("claude", "oliver"),
                ("claude-2", "olive"),
                ("claude-3", "o"),
            ],
            &Map::new(),
        );
        assert_eq!(tags, ["O", "L", "2"]);
    }

    /// An `icon` the user set wins over the letter and is never picked
    /// for another account; the older two-letter `tag` still gives its
    /// first letter.
    #[test]
    fn an_override_wins_and_is_never_taken_by_another() {
        let mut overrides = Map::new();
        overrides.insert(
            "claude-2".to_string(),
            AccountTagOverride {
                icon: Some("O".into()),
                tint: Some(4),
                ..AccountTagOverride::default()
            },
        );
        let seeds = [("claude", "oliver"), ("claude-2", "work")];
        assert_eq!(tags_of(&seeds, &overrides), ["L", "O"]);
        let seeds: Vec<(String, String)> = seeds
            .iter()
            .map(|(id, seed)| (id.to_string(), seed.to_string()))
            .collect();
        let tags = account_tags(&seeds, &overrides);
        assert_eq!(
            tags["claude-2"],
            AccountTag {
                mark: "O".into(),
                tint: 4
            }
        );
        assert_eq!(tags["claude"].tint, 0, "registry order picks the rest");

        overrides.insert(
            "claude-2".to_string(),
            AccountTagOverride {
                tag: Some("wk".into()),
                ..AccountTagOverride::default()
            },
        );
        assert_eq!(tags_of(&[("claude-2", "x")], &overrides), ["W"]);
    }

    /// A glyph is kept as typed, one character of it, and only one a chip
    /// can hold.
    #[test]
    fn a_mark_is_one_character_a_chip_can_hold() {
        assert_eq!(fit_mark(" ★ and more").as_deref(), Some("★"));
        assert_eq!(fit_mark("🚀").as_deref(), Some("🚀"));
        assert_eq!(fit_mark("w").as_deref(), Some("w"));
        assert_eq!(fit_mark("  "), None);
        assert_eq!(fit_mark("\u{0301}"), None, "a lone combining mark");
    }

    use super::*;

    /// A temp home holding the default account's dir, its record in
    /// `~/.claude.json` as Claude Code keeps it, and a pinned config.
    struct Machine {
        home: tempfile::TempDir,
        config: PathBuf,
    }

    impl Machine {
        fn new(config: &str) -> Self {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join(".claude")).unwrap();
            let config_path = home.path().join("config.json");
            std::fs::write(&config_path, config).unwrap();
            Self {
                home,
                config: config_path,
            }
        }

        fn run<T>(&self, f: impl FnOnce() -> T) -> T {
            let places = Places::in_home(self.home.path());
            crate::paths_util::with_places(places, || {
                crate::config::with_config_path(self.config.clone(), f)
            })
        }

        fn sign(&self, file: &str, email: Option<&str>) {
            let path = self.home.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let body = match email {
                Some(email) => serde_json::json!({
                    "numStartups": 1,
                    "oauthAccount": {"emailAddress": email, "accountUuid": "u"}
                }),
                None => serde_json::json!({"numStartups": 1}),
            };
            std::fs::write(path, body.to_string()).unwrap();
        }
    }

    fn label_of(cfg: &Config, id: &str) -> String {
        cfg.effective_harness_by_id(id).display_label().to_string()
    }

    /// Two accounts stay signed in at once, each its own login read from
    /// its own record — no warning, as two logins are two subscriptions —
    /// and signing one out leaves the other signed in.
    #[test]
    fn both_accounts_stay_signed_in_at_once() {
        let m = Machine::new("{}");
        let two = m.home.path().join(".claude-2");
        std::fs::write(
            &m.config,
            serde_json::json!({"claude_accounts": [
                {"id": "claude-2", "config_dir": two.display().to_string()}
            ]})
            .to_string(),
        )
        .unwrap();
        m.sign(".claude.json", Some("a@b.co"));
        m.sign(".claude-2/.claude.json", Some("c@d.co"));
        m.run(|| {
            refresh_now();
            let cfg = Config::load();
            assert_eq!(label_of(&cfg, "claude"), "a@b.co");
            assert_eq!(label_of(&cfg, "claude-2"), "c@d.co");
            assert!(same_account_groups(&cfg.harness_registry()).is_empty());
        });
        m.sign(".claude.json", None);
        m.run(|| {
            refresh_now();
            let cfg = Config::load();
            assert_eq!(label_of(&cfg, "claude"), "Claude (not signed in)");
            assert_eq!(
                label_of(&cfg, "claude-2"),
                "c@d.co",
                "the other stays signed in"
            );
        });
    }

    /// Every account is named after the email its own record holds — the
    /// default one's in `~/.claude.json`, an extra one's inside its dir —
    /// and only once a read has landed.
    #[test]
    fn accounts_are_named_after_their_records() {
        let m = Machine::new("{}");
        let two = m.home.path().join(".claude-2");
        std::fs::write(
            &m.config,
            serde_json::json!({"claude_accounts": [
                {"id": "claude-2", "config_dir": two.display().to_string()}
            ]})
            .to_string(),
        )
        .unwrap();
        m.run(|| {
            assert_eq!(
                label_of(&Config::load(), "claude"),
                "Claude",
                "nothing read yet"
            );
            m.sign(".claude.json", Some("a@b.co"));
            std::fs::create_dir_all(&two).unwrap();
            assert!(refresh_now());
            let cfg = Config::load();
            assert_eq!(label_of(&cfg, "claude"), "a@b.co");
            assert_eq!(label_of(&cfg, "claude-2"), "Claude (not signed in)");
            assert_eq!(
                short_name(AgentKind::Claude, None).as_deref(),
                Some("a@b.co")
            );
            assert_eq!(short_name(AgentKind::Claude, Some("claude-2")), None);
            m.sign(".claude-2/.claude.json", Some("c@d.co"));
            assert!(refresh_now());
            assert!(!refresh_now(), "nothing moved since");
            let cfg = Config::load();
            assert_eq!(label_of(&cfg, "claude-2"), "c@d.co");
            assert_eq!(
                short_name(AgentKind::Claude, Some("claude-2")).as_deref(),
                Some("c@d.co")
            );
            assert!(same_account_groups(&cfg.harness_registry()).is_empty());
        });
    }

    /// One account alone is `claude` on a card, as it always was: the
    /// email would only repeat what every card says.
    #[test]
    fn a_lone_account_keeps_its_short_name() {
        let m = Machine::new("{}");
        m.sign(".claude.json", Some("a@b.co"));
        m.run(|| {
            refresh_now();
            assert_eq!(label_of(&Config::load(), "claude"), "Claude (a@b.co)");
            assert_eq!(short_name(AgentKind::Claude, None), None);
        });
    }

    /// A name typed as the label it was shown — email and all — is not
    /// given the email a second time; any other name is.
    #[test]
    fn a_name_holding_the_email_is_not_doubled() {
        let m = Machine::new("{}");
        m.sign(".claude.json", Some("a@b.co"));
        m.run(|| {
            refresh_now();
            let record = record_of(&Config::load().raw_harness_registry()[0]).unwrap();
            for lone in [true, false] {
                let of = |name| label(name, &record, lone);
                assert_eq!(of("Claude (A@b.co)"), "Claude (A@b.co)");
                assert_eq!(of("Personal"), "a@b.co (Personal)");
            }
            assert_eq!(label("Claude", &record, true), "Claude (a@b.co)");
            assert_eq!(label("Claude", &record, false), "a@b.co");
        });
    }

    /// A `harnesses` entry is no account, whatever its `env` pins and
    /// whatever an older release let it say about hooks: it runs the
    /// program its id names, with no email to its name.
    #[test]
    fn a_harnesses_entry_is_no_account() {
        let m = Machine::new("{}");
        let b = m.home.path().join(".claude-b");
        std::fs::write(
            &m.config,
            serde_json::json!({"harnesses": {
                "claude-b": {"label": "Claude B", "program": "claude", "hooks": "claude",
                             "resume_flag": "--resume",
                             "env": {"CLAUDE_CONFIG_DIR": b.display().to_string()}}
            }})
            .to_string(),
        )
        .unwrap();
        m.sign(".claude-b/.claude.json", Some("b@b.co"));
        m.run(|| {
            refresh_now();
            let cfg = Config::load();
            assert_eq!(label_of(&cfg, "claude-b"), "Claude B");
            let entry = cfg.effective_harness_by_id("claude-b");
            assert!(!entry.is_claude_account());
            assert_eq!(entry.program, "claude-b");
            assert!(!cfg
                .account_rows()
                .contains(&crate::config::AccountRow::Account("claude-b".into())));
            assert!(rename("claude-b", "X").is_err(), "no Claude account");
        });
    }

    /// Two dirs signed in as one email are flagged with how to fix it.
    #[test]
    fn the_same_email_twice_is_flagged() {
        let m = Machine::new("{}");
        let two = m.home.path().join(".claude-2");
        std::fs::write(
            &m.config,
            serde_json::json!({"claude_accounts": [
                {"id": "claude-2", "config_dir": two.display().to_string()}
            ]})
            .to_string(),
        )
        .unwrap();
        m.sign(".claude.json", Some("a@b.co"));
        m.sign(".claude-2/.claude.json", Some("A@b.co"));
        m.run(|| {
            refresh_now();
            let groups = same_account_groups(&Config::load().harness_registry());
            assert_eq!(
                groups,
                [(
                    "a@b.co".to_string(),
                    vec!["~/.claude".to_string(), "~/.claude-2".to_string()]
                )]
            );
            let warning = same_account_warning(&groups[0].0, &groups[0].1).join("\n");
            assert!(warning.contains("~/.claude and ~/.claude-2"), "{warning}");
            assert!(warning.contains("private browser window"), "{warning}");
            assert!(warning.contains("--email"), "{warning}");
        });
    }

    /// The sign-in is Claude Code's own, in the account's dir, its CLI the
    /// account's program; `--email` only when one was typed.
    #[test]
    fn sign_in_runs_claude_auth_in_the_accounts_dir() {
        let m = Machine::new("{}");
        let two = m.home.path().join(".claude-2");
        std::fs::create_dir_all(&two).unwrap();
        let mut entry = orion_core::harness::builtin("claude").unwrap();
        entry.id = "claude-2".into();
        entry
            .env
            .insert("CLAUDE_CONFIG_DIR".into(), two.display().to_string());
        // The sign-in's browser is orion's private-window opener.
        let browser = |env: &[(String, String)]| {
            env.iter()
                .find(|(name, _)| name == "BROWSER")
                .map(|(_, value)| PathBuf::from(value))
        };
        m.run(|| {
            let login = login_command(&entry, Some(" b@b.co "));
            assert_eq!(login.program, "claude");
            assert_eq!(login.args, ["auth", "login", "--email", "b@b.co"]);
            assert_eq!(
                login.env[0],
                ("CLAUDE_CONFIG_DIR".to_string(), two.display().to_string())
            );
            let opener = browser(&login.env).expect("the private-window opener");
            assert!(opener.ends_with("claude-sign-in-browser"), "{opener:?}");
            assert!(opener.is_file());
            assert_eq!(login.cwd, two);
            assert_eq!(login.title, "Sign in · ~/.claude-2");
            assert_eq!(login_command(&entry, Some("")).args, ["auth", "login"]);
            let logout = logout_command(&entry);
            assert_eq!(logout.args, ["auth", "logout"]);
            assert_eq!(logout.env, login.env[..1], "no browser to sign out");
            // The default account runs as orion was started: no dir of its
            // own to set.
            let claude = orion_core::harness::builtin("claude").unwrap();
            let login = login_command(&claude, None);
            assert!(login.env.iter().all(|(name, _)| name == "BROWSER"));
            assert_eq!(login.cwd, m.home.path().join(".claude"));
            assert_eq!(login.title, "Sign in · ~/.claude");
        });
    }

    /// The sign-in's browser opens the page in a private window: the
    /// default browser's when it has one, else the first installed of the
    /// rest — and as Claude would itself when none of them is there.
    #[test]
    fn the_sign_in_page_opens_in_a_private_window() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = dir.path().join("log");
        // `open` logs each call and finds only the apps in $INSTALLED;
        // `osascript` names $DEFAULT as the default browser.
        let stub = |name: &str, body: String| {
            let path = bin.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        stub(
            "open",
            format!(
                r#"echo "$*" >> '{}'
[ "$1" = -nb ] || exit 0
case " $INSTALLED " in *" $2 "*) exit 0 ;; *) exit 1 ;; esac"#,
                log.display()
            ),
        );
        stub("osascript", r#"printf '%s\n' "$DEFAULT""#.into());
        let script = write_private_browser(dir.path()).unwrap();
        let url = "http://localhost:4321/callback?code=x";
        let run = |default: &str, installed: &str| -> Vec<String> {
            let _ = std::fs::remove_file(&log);
            let status = std::process::Command::new(&script)
                .arg(url)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("DEFAULT", default)
                .env("INSTALLED", installed)
                .status()
                .unwrap();
            assert!(status.success());
            let calls = std::fs::read_to_string(&log).unwrap();
            calls.lines().map(String::from).collect()
        };
        assert_eq!(
            run("com.brave.Browser", "com.google.Chrome com.brave.Browser"),
            [format!("-nb com.brave.Browser --args --incognito {url}")],
            "the default browser first"
        );
        assert_eq!(
            run("com.apple.Safari", "org.mozilla.firefox"),
            [
                format!("-nb com.google.Chrome --args --incognito {url}"),
                format!("-nb org.mozilla.firefox --args --private-window {url}"),
            ],
            "Safari has no private flag: the first of the rest installed"
        );
        let calls = run("com.apple.Safari", "");
        assert_eq!(calls.len(), PRIVATE_BROWSERS.len() + 1);
        assert_eq!(calls.last().unwrap(), url, "none: the page as before");
    }

    /// With no email an account takes the first number free, past any dir
    /// already there; with one, its id is the email's, past a harness of
    /// the user's own by that id.
    #[test]
    fn a_new_account_is_numbered_or_goes_by_its_email() {
        let m = Machine::new(r#"{"harnesses": {"claude-b-c-co": {"program": "/bin/b"}}}"#);
        let dir = |id: &str| m.home.path().join(format!(".{id}"));
        m.run(|| {
            let id = |email| plan_new(&Config::load(), email).unwrap().id;
            assert_eq!(id(""), "claude-2");
            std::fs::create_dir_all(dir("claude-2")).unwrap();
            assert_eq!(id(""), "claude-3", "a dir there is somebody's");
            assert_eq!(id("A.B@c.co"), "claude-a-b-c-co");
            std::fs::create_dir_all(dir("claude-a-b-c-co")).unwrap();
            assert_eq!(id("A.B@c.co"), "claude-a-b-c-co", "its own dir, adopted");
            assert_eq!(id("b@c.co"), "claude-b-c-co-2");
            assert_eq!(id("é@é"), "claude-3", "nothing in it to name a dir by");
        });
    }

    /// Adding links what the default account has of the shared setup —
    /// never its login, its transcripts or over anything already in the
    /// new dir — and writes the two-key entry.
    #[test]
    fn adding_an_account_shares_the_setup_and_nothing_else() {
        let m = Machine::new("{}");
        let main = m.home.path().join(".claude");
        std::fs::write(main.join("CLAUDE.md"), "be terse").unwrap();
        std::fs::write(main.join("settings.json"), "{}").unwrap();
        std::fs::create_dir_all(main.join("skills/review")).unwrap();
        std::fs::create_dir_all(main.join("projects/-x")).unwrap();
        std::fs::write(main.join(".credentials.json"), "secret").unwrap();
        m.run(|| {
            let new = plan_new(&Config::load(), "c@d.co").unwrap();
            std::fs::create_dir_all(&new.dir).unwrap();
            std::fs::write(new.dir.join("settings.json"), r#"{"own": true}"#).unwrap();
            let note = add("c@d.co").unwrap().note;
            assert!(
                note.ends_with("; it shares CLAUDE.md and skills with ~/.claude"),
                "{note}"
            );
            assert_eq!(
                std::fs::read_link(new.dir.join("CLAUDE.md")).unwrap(),
                main.join("CLAUDE.md")
            );
            assert_eq!(
                std::fs::read_to_string(new.dir.join("settings.json")).unwrap(),
                r#"{"own": true}"#,
                "never replaced"
            );
            for private in ["projects", ".credentials.json", ".claude.json"] {
                assert!(!new.dir.join(private).exists(), "{private}");
            }
            let saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&m.config).unwrap()).unwrap();
            assert_eq!(
                saved["claude_accounts"],
                serde_json::json!([
                    {"id": "claude-c-d-co", "config_dir": new.dir.display().to_string()}
                ])
            );
        });
    }

    /// Removing takes the entry, its deltas and the ⌘N default with it,
    /// signs it out, and leaves the dir where it is.
    #[test]
    fn removing_an_account_signs_it_out_and_keeps_its_dir() {
        let m = Machine::new("{}");
        let two = m.home.path().join(".claude-2");
        std::fs::create_dir_all(&two).unwrap();
        std::fs::write(
            &m.config,
            serde_json::json!({
                "claude_accounts": [{"id": "claude-2", "config_dir": two.display().to_string()}],
                "harnesses": {"claude-2": {"model_default": "opus"}},
                "quick_prompt_kind": "claude-2"
            })
            .to_string(),
        )
        .unwrap();
        m.run(|| {
            let removed = remove("claude-2").unwrap();
            assert_eq!(
                removed.note,
                "removed claude-2; ~/.claude-2 keeps its settings and history"
            );
            let logout = removed.sign_out.expect("nobody has read that it is out");
            assert_eq!(logout.args, ["auth", "logout"]);
            assert_eq!(
                logout.env,
                [("CLAUDE_CONFIG_DIR".to_string(), two.display().to_string())],
                "its own login, never the default account's"
            );
            let cfg = Config::load();
            assert!(cfg.claude_accounts.is_empty());
            assert!(!cfg.harnesses.contains_key("claude-2"));
            assert_eq!(cfg.quick_prompt_kind, "claude");
            assert!(two.is_dir());
            assert!(remove("claude-2").is_err(), "gone already");
        });
    }

    /// The default account and `claude-2`, in `m`'s home, both signed in.
    fn two_accounts(m: &Machine, first: &str, second: &str) -> PathBuf {
        let two = m.home.path().join(".claude-2");
        std::fs::write(
            &m.config,
            serde_json::json!({"claude_accounts": [
                {"id": "claude-2", "config_dir": two.display().to_string()}
            ]})
            .to_string(),
        )
        .unwrap();
        m.sign(".claude.json", Some(first));
        m.sign(".claude-2/.claude.json", Some(second));
        two
    }

    fn agent(kind: AgentKind, custom: Option<&str>) -> orion_core::Agent {
        orion_core::Agent {
            id: orion_core::AgentId("a".into()),
            worktree_id: orion_core::WorktreeId("w".into()),
            name: "a".into(),
            status: orion_core::AgentStatus::NeedsFeedback,
            archived: false,
            archived_at: 0,
            unseen: false,
            kind,
            custom_harness: custom.map(str::to_string),
            model: None,
            effort: None,
            session_id: Some("sid".into()),
            sort_order: 0,
            status_changed_at: 0,
            alive: true,
            recent_prompts: Vec::new(),
            usage_limit: None,
            automation: None,
        }
    }

    /// A removal strands the sessions on that account alone — archived
    /// ones too — and the dialog names them and where they can go.
    #[test]
    fn removing_an_account_names_the_sessions_it_strands() {
        let named = |name: &str, kind, custom| orion_core::Agent {
            name: name.into(),
            ..agent(kind, custom)
        };
        let agents = vec![
            named("one", AgentKind::Claude, Some("claude-2")),
            orion_core::Agent {
                archived: true,
                ..named("two", AgentKind::Claude, Some("claude-2"))
            },
            named("default", AgentKind::Claude, None),
            named("other", AgentKind::Claude, Some("claude-3")),
        ];
        let on: Vec<&str> = sessions_on(&agents, "claude-2")
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(on, ["one", "two"]);
        assert!(sessions_on(&agents, "claude-4").is_empty());

        assert_eq!(stranded_note(&[], "Continue on (⇧C)", None), "");
        let names: Vec<String> = ["a", "b", "c", "d", "e"].map(String::from).to_vec();
        let note = stranded_note(&names, "Continue on (⇧C)", Some("a@b.co (Personal)"));
        assert!(
            note.starts_with("5 sessions run on it — a, b, c and 2 more"),
            "{note}"
        );
        assert!(note.contains("Continue on (⇧C) moves each to a@b.co (Personal) — the same login"));
        let one = stranded_note(&names[..1], "Continue on (⇧C)", None);
        assert!(one.starts_with("1 session runs on it — a —"), "{one}");
        assert!(one.contains("to another account first"), "{one}");
    }

    /// **Continue on** names the other account by its email, and says so
    /// when that email is the session's own: same login, same limit.
    #[test]
    fn continue_on_names_the_account_and_marks_the_same_one() {
        let m = Machine::new("{}");
        two_accounts(&m, "a@b.co", "other@d.co");
        m.run(|| {
            refresh_now();
            assert_eq!(
                Config::load().continue_targets(&agent(AgentKind::Claude, None)),
                [("claude-2".to_string(), "other@d.co".to_string())]
            );
        });
        m.sign(".claude-2/.claude.json", Some("a@b.co"));
        m.run(|| {
            refresh_now();
            let cfg = Config::load();
            assert_eq!(
                cfg.continue_targets(&agent(AgentKind::Claude, None)),
                [("claude-2".to_string(), "a@b.co · same account".to_string())]
            );
            assert_eq!(
                cfg.continue_targets(&agent(AgentKind::Claude, Some("claude-2"))),
                [("claude".to_string(), "a@b.co · same account".to_string())]
            );
        });
    }

    /// Short of room — a card, the quick prompt, a preset — an account is
    /// its email once there are two; a signed-out one keeps its id.
    #[test]
    fn short_of_room_an_account_is_its_email() {
        let m = Machine::new("{}");
        two_accounts(&m, "a@b.co", "c@d.co");
        m.run(|| {
            refresh_now();
            let cfg = Config::load();
            assert_eq!(
                crate::quick_prompt::harness_name(AgentKind::Claude, None),
                "a@b.co"
            );
            assert_eq!(
                crate::agent_picker::session_harness_badge_in(
                    &agent(AgentKind::Claude, Some("claude-2")),
                    &cfg
                ),
                "c@d.co"
            );
            assert_eq!(
                crate::quick_prompt::harness_name(AgentKind::Codex, None),
                "codex"
            );
            let preset = crate::agent_presets::AgentPreset {
                name: "r".into(),
                kind: AgentKind::Claude,
                custom_harness: Some("claude-2".into()),
                follow_box: None,
                model: Some("opus".into()),
                effort: None,
                text: String::new(),
                skip_task: false,
                system: None,
            };
            assert_eq!(preset.spec_label(), "c@d.co · opus");
        });
        m.sign(".claude-2/.claude.json", None);
        m.run(|| {
            refresh_now();
            assert_eq!(
                crate::agent_picker::session_harness_badge_in(
                    &agent(AgentKind::Claude, Some("claude-2")),
                    &Config::load()
                ),
                "claude-2",
                "not its whole `Claude (not signed in)` label"
            );
        });
    }

    /// `⌘N` can start on any account: the Accounts tab's **New agents on** row
    /// steps through them right after `claude`, names one by its email,
    /// and one switched off steps aside to Claude.
    #[test]
    fn the_quick_prompt_can_start_on_another_account() {
        let m = Machine::new("{}");
        two_accounts(&m, "a@b.co", "c@d.co");
        m.run(|| {
            refresh_now();
            let mut cfg = Config::load();
            assert_eq!(
                cfg.quick_prompt_choices()[..3],
                ["claude", "claude-2", "codex"]
            );
            // The default account reads as its email too, not
            // the bare `claude` it is stored as.
            assert_eq!(
                cfg.value_label(crate::config::SettingKind::QuickPromptKind),
                "a@b.co"
            );
            assert!(rename("claude", "Personal").is_ok());
            assert_eq!(
                Config::load().value_label(crate::config::SettingKind::QuickPromptKind),
                "a@b.co (Personal)"
            );
            let (tab, row) =
                crate::config::locate(crate::config::SettingKind::QuickPromptKind).unwrap();
            cfg.cycle(tab, row, 1);
            assert_eq!(cfg.quick_prompt_kind, "claude-2");
            assert_eq!(
                cfg.quick_prompt_harness(),
                (AgentKind::Claude, Some("claude-2".to_string()))
            );
            assert_eq!(
                cfg.value_label(crate::config::SettingKind::QuickPromptKind),
                "c@d.co"
            );
            let launch = crate::quick_prompt::QuickLaunch::from_config(
                crate::quick_prompt::QuickTarget::Worktree(orion_core::WorktreeId("w".into())),
                &cfg,
            );
            assert_eq!(
                (launch.kind, launch.custom.as_deref()),
                (AgentKind::Claude, Some("claude-2"))
            );
            cfg.claude_accounts[0].enabled = false;
            assert_eq!(cfg.quick_prompt_harness(), (AgentKind::Claude, None));
        });
    }

    /// An account an older release let follow Claude's model and effort
    /// gets its own copy of them, so it launches as it did; from then on
    /// each account's are its own, and a change to one leaves the other.
    #[test]
    fn an_account_keeps_the_defaults_it_followed_as_its_own() {
        let m = Machine::new("{}");
        let two = m.home.path().join(".claude-2");
        std::fs::write(
            &m.config,
            serde_json::json!({
                "claude_model": "opus",
                "claude_effort": "high",
                "claude_accounts": [{"id": "claude-2", "config_dir": two.display().to_string()}]
            })
            .to_string(),
        )
        .unwrap();
        m.run(|| {
            let mut cfg = Config::load();
            let row = cfg.effective_harness_by_id("claude-2");
            assert_eq!(
                (row.default_model(), row.default_effort()),
                (Some("opus"), Some("high"))
            );
            let (_, model) = cfg
                .agent_rows()
                .iter()
                .position(|(id, f)| id == "claude-2" && *f == crate::config::HarnessField::Model)
                .map(|i| (0, cfg.agent_rows_from() + i))
                .unwrap();
            cfg.cycle(crate::config::accounts_tab(), model, 1);
            let row = cfg.effective_harness_by_id("claude-2");
            assert_ne!(row.default_model(), Some("opus"), "its own now");
            assert_eq!(
                cfg.effective_harness_by_id("claude").default_model(),
                Some("opus"),
                "Claude's stays"
            );
            assert!(cfg.harnesses["claude-2"].model_default.is_some());
            // Its switch is its entry's.
            let (_, enabled) = cfg
                .agent_rows()
                .iter()
                .position(|(id, f)| id == "claude-2" && *f == crate::config::HarnessField::Enabled)
                .map(|i| (0, cfg.agent_rows_from() + i))
                .unwrap();
            cfg.cycle(crate::config::accounts_tab(), enabled, 0);
            assert!(!cfg.claude_accounts[0].enabled);
            assert!(cfg.harnesses["claude-2"].enabled.is_none());
        });
    }

    /// The Accounts tab lists every account under its own section, each
    /// harness section of an added account headed with its dir, and the
    /// same-account warning under the accounts it is about.
    #[test]
    fn the_agents_tab_lists_the_accounts_and_warns_once() {
        let m = Machine::new("{}");
        two_accounts(&m, "a@b.co", "a@b.co");
        m.run(|| {
            refresh_now();
            let cfg = Config::load();
            use crate::config::{AccountRow, SettingsRow};
            assert_eq!(
                cfg.account_rows(),
                [
                    AccountRow::Account("claude".into()),
                    AccountRow::Account("claude-2".into()),
                    AccountRow::Add
                ]
            );
            assert_eq!(cfg.section_title("claude"), "a@b.co");
            assert_eq!(cfg.section_title("claude-2"), "a@b.co · ~/.claude-2");
            assert_eq!(
                cfg.account_value(&AccountRow::Account("claude-2".into())),
                "on · ~/.claude-2 · same as ~/.claude"
            );
            assert_eq!(cfg.account_value(&AccountRow::Add), "by its email");
            let rows = crate::config::settings_rows(crate::config::accounts_tab(), 0);
            let add = crate::config::ACCOUNTS_HEAD.len() + 2;
            let at = rows
                .iter()
                .position(|row| *row == SettingsRow::Setting(add))
                .unwrap();
            assert!(
                matches!(&rows[at + 1], SettingsRow::Note(note)
                    if note.starts_with("⚠ ~/.claude and ~/.claude-2 are signed in as one account")),
                "{rows:?}"
            );
            let notes = rows
                .iter()
                .filter(|row| matches!(row, SettingsRow::Note(_)))
                .count();
            assert_eq!(notes, 4, "one warning, four lines");
        });
    }

    /// A hand-edited entry the registry can't take is named under the
    /// section, with why, rather than vanishing.
    #[test]
    fn an_entry_left_out_says_why() {
        let m = Machine::new(
            r#"{"claude_accounts": [
                {"id": "claude-2", "config_dir": ".claude-2"},
                {"id": "codex", "config_dir": "/srv/codex"}
            ]}"#,
        );
        m.run(|| {
            let notes = Config::load().account_notes();
            assert_eq!(notes.len(), 2, "{notes:?}");
            assert!(
                notes[0].contains("give an absolute or ~/ path"),
                "{notes:?}"
            );
            assert!(notes[1].contains("collides with a built-in"), "{notes:?}");
            assert!(notes.iter().all(|n| n.ends_with("left out")));
        });
    }

    /// `m`'s config, written whole.
    fn config(m: &Machine, value: serde_json::Value) {
        std::fs::write(&m.config, value.to_string()).unwrap();
    }

    /// A nickname goes after the email wherever the account is listed, and
    /// is what a card says short of room — signed in or not, since a
    /// nickname says which account better than an id does.
    #[test]
    fn a_nickname_goes_after_the_email() {
        let m = Machine::new("{}");
        let work = m.home.path().join(".claude-work");
        config(
            &m,
            serde_json::json!({"claude_accounts": [
                {"id": "claude-work", "config_dir": work.display().to_string(), "name": "Work"}
            ]}),
        );
        m.sign(".claude.json", Some("a@b.co"));
        std::fs::create_dir_all(&work).unwrap();
        m.run(|| {
            refresh_now();
            let cfg = Config::load();
            assert_eq!(label_of(&cfg, "claude-work"), "Work (not signed in)");
            assert_eq!(label_of(&cfg, "claude"), "a@b.co");
            assert_eq!(
                short_name(AgentKind::Claude, Some("claude-work")).as_deref(),
                Some("Work"),
                "named, so not its id even signed out"
            );
            assert_eq!(
                short_name(AgentKind::Claude, None).as_deref(),
                Some("a@b.co"),
                "unnamed: its email, as ever"
            );
            assert_eq!(
                cfg.section_title("claude-work"),
                "Work (not signed in) · ~/.claude-work"
            );
        });
        m.sign(".claude-work/.claude.json", Some("w@corp.co"));
        m.run(|| {
            refresh_now();
            assert_eq!(label_of(&Config::load(), "claude-work"), "w@corp.co (Work)");
            assert_eq!(
                short_name(AgentKind::Claude, Some("claude-work")).as_deref(),
                Some("Work")
            );
        });
    }

    /// Signing in as someone else is all it takes to change an account's
    /// email: every name follows, and the id, the dir and the nickname
    /// stay.
    #[test]
    fn signing_in_as_someone_else_moves_only_the_email() {
        let m = Machine::new("{}");
        two_accounts(&m, "a@b.co", "c@d.co");
        m.run(|| {
            refresh_now();
            rename("claude-2", "Work").unwrap();
            let before = Config::load().claude_accounts;
            m.sign(".claude-2/.claude.json", Some("someone-else@d.co"));
            assert!(refresh_now());
            let cfg = Config::load();
            assert_eq!(label_of(&cfg, "claude-2"), "someone-else@d.co (Work)");
            assert_eq!(cfg.claude_accounts, before);
        });
    }

    /// An email makes the account: its id and dir come from it, it shares
    /// the default account's setup, and it is still to be signed in. What
    /// was typed is kept in the dir, for the next try.
    #[test]
    fn an_account_is_added_by_its_email() {
        let m = Machine::new("{}");
        let home = m.home.path();
        std::fs::write(home.join(".claude/CLAUDE.md"), "be terse").unwrap();
        m.sign(".claude.json", Some("a@b.co"));
        m.run(|| {
            refresh_now();
            let added = add(" Me.Too@corp.co ").unwrap();
            assert_eq!(
                (added.id.as_str(), added.sign_in),
                ("claude-me-too-corp-co", true)
            );
            assert_eq!(
                added.note,
                "added Me.Too@corp.co in ~/.claude-me-too-corp-co; it shares CLAUDE.md with \
                 ~/.claude"
            );
            let dir = home.join(".claude-me-too-corp-co");
            assert_eq!(
                std::fs::read_link(dir.join("CLAUDE.md")).unwrap(),
                home.join(".claude/CLAUDE.md")
            );
            let cfg = Config::load();
            assert_eq!(cfg.claude_accounts[0].dir(), dir);
            assert!(cfg.harnesses.is_empty(), "no nickname, no entry");

            // The sign-in was closed: the row is there, and asking again,
            // there or by Add, comes back to it.
            refresh_now();
            let cfg = Config::load();
            assert_eq!(label_of(&cfg, &added.id), "Claude (not signed in)");
            assert_eq!(email_to_sign_in(&cfg, &added.id), "Me.Too@corp.co");
            let again = add("me.too@corp.co").unwrap();
            assert_eq!((&again.id, again.sign_in), (&added.id, true));
            assert_eq!(Config::load().claude_accounts.len(), 1);

            // Nothing typed is the browser's choice, in the next number.
            let blank = add("").unwrap();
            assert_eq!((blank.id.as_str(), blank.sign_in), ("claude-2", true));
            assert_eq!(email_to_sign_in(&Config::load(), "claude-2"), "");
        });
    }

    /// An email an account is signed in as adds nothing, whatever that
    /// account's id; what is no email is refused.
    #[test]
    fn an_email_already_here_is_that_account() {
        let m = Machine::new("{}");
        two_accounts(&m, "a@b.co", "c@d.co");
        m.run(|| {
            refresh_now();
            persist_off("claude-2");
            let added = add("C@d.co").unwrap();
            assert_eq!((added.id.as_str(), added.sign_in), ("claude-2", false));
            assert_eq!(
                added.note,
                "C@d.co is already signed in: it is this account"
            );
            let cfg = Config::load();
            assert_eq!(cfg.claude_accounts.len(), 1);
            assert!(cfg.claude_accounts[0].enabled, "asked for, so on");
            assert_eq!(add("a@b.co").unwrap().id, "claude");
            for wrong in ["work", "a@", "@b.co", "a b@c.co", "a@b@c.co"] {
                assert!(add(wrong).unwrap_err().contains("is no email"), "{wrong}");
            }
            assert_eq!(Config::load().claude_accounts.len(), 1);
        });
    }

    fn persist_off(id: &str) {
        crate::config::persist(|cfg| {
            cfg.cycle_agent_row(id, crate::config::HarnessField::Enabled, 0)
        });
    }

    /// The id an email makes can be spoken for — by an account since signed
    /// in as someone else, or a dir with somebody else's login in it: the
    /// new one takes a number, never their history.
    #[test]
    fn an_email_never_takes_another_accounts_dir() {
        let m = Machine::new("{}");
        m.sign(".claude.json", Some("a@b.co"));
        m.run(|| {
            assert_eq!(add("c@d.co").unwrap().id, "claude-c-d-co");
            m.sign(".claude-c-d-co/.claude.json", Some("else@d.co"));
            m.sign(".claude-c-d-co-2/.claude.json", Some("other@d.co"));
            refresh_now();
            let added = add("c@d.co").unwrap();
            assert_eq!(
                (added.id.as_str(), added.sign_in),
                ("claude-c-d-co-3", true)
            );
        });
    }

    /// A rename moves the nickname and nothing else: the id sessions point
    /// back at and the dir the login lives in stay. Every account's name
    /// is its `harnesses` label, beside its model and effort, gone with
    /// the delta when cleared.
    #[test]
    fn renaming_moves_only_the_name() {
        let m = Machine::new("{}");
        let two = m.home.path().join(".claude-2");
        config(
            &m,
            serde_json::json!({
                "claude_accounts": [{"id": "claude-2", "config_dir": two.display().to_string()}],
                "harnesses": {"claude-2": {"model_default": "opus"}}
            }),
        );
        m.sign(".claude.json", Some("a@b.co"));
        m.run(|| {
            refresh_now();
            assert_eq!(current_name(&Config::load(), "claude-2"), "");
            assert_eq!(
                rename("claude-2", " Work ").unwrap(),
                "claude-2 is Work for short now",
                "nobody signed in to name it by"
            );
            let cfg = Config::load();
            let account = &cfg.claude_accounts[0];
            assert_eq!(
                (account.id.as_str(), account.config_dir.clone()),
                ("claude-2", two.display().to_string())
            );
            assert_eq!(current_name(&cfg, "claude-2"), "Work");
            let over = &cfg.harnesses["claude-2"];
            assert_eq!(
                (over.label.as_deref(), over.model_default.as_deref()),
                (Some("Work"), Some("opus")),
                "beside its model"
            );
            rename("claude-2", "").unwrap();
            let cfg = Config::load();
            assert_eq!(current_name(&cfg, "claude-2"), "");
            assert_eq!(cfg.harnesses["claude-2"].label, None, "the model stays");

            // The default account.
            rename("claude", "Personal").unwrap();
            let cfg = Config::load();
            assert_eq!(cfg.harnesses["claude"].label.as_deref(), Some("Personal"));
            assert_eq!(label_of(&cfg, "claude"), "a@b.co (Personal)");
            assert_eq!(current_name(&cfg, "claude"), "Personal");
            assert!(refresh_now(), "the cards' short name moved");
            assert_eq!(
                short_name(AgentKind::Claude, None).as_deref(),
                Some("Personal")
            );
            let note = rename("claude", "").unwrap();
            assert_eq!(note, "a@b.co has no nickname now");
            let cfg = Config::load();
            assert!(!cfg.harnesses.contains_key("claude"), "nothing left of it");
            assert_eq!(label_of(&cfg, "claude"), "a@b.co");

            assert!(rename("codex", "X").is_err(), "no Claude account");
        });
    }

    /// Removing an account signs it out and keeps its dir, and adding its
    /// email again takes both back, under the id its sessions point at —
    /// even an id the email would not have made, and with the login gone
    /// from the dir.
    #[test]
    fn a_removed_account_comes_back_by_its_email() {
        let m = Machine::new("{}");
        let two = two_accounts(&m, "a@b.co", "c@d.co");
        m.run(|| {
            refresh_now();
            rename("claude-2", "Work").unwrap();
            let removed = remove("claude-2").unwrap();
            assert!(removed.sign_out.is_some());
            m.sign(".claude-2/.claude.json", None);
            refresh_now();
            let cfg = Config::load();
            assert!(cfg.claude_accounts.is_empty());
            assert!(cfg.harnesses.is_empty(), "its nickname with it");
            assert!(two.is_dir());

            assert_eq!(add("new@d.co").unwrap().id, "claude-new-d-co");
            let back = add("c@d.co").unwrap();
            assert_eq!((back.id.as_str(), back.sign_in), ("claude-2", true));
            assert!(
                back.note.contains("already on this machine, its history"),
                "{}",
                back.note
            );
            assert_eq!(Config::load().claude_accounts[1].dir(), two);
        });
    }

    /// A dir still signed in as the email is taken as it is, with no second
    /// sign-in.
    #[test]
    fn a_dir_already_signed_in_needs_no_sign_in() {
        let m = Machine::new("{}");
        m.sign(".claude.json", Some("a@b.co"));
        m.sign(".claude-c-d-co/.claude.json", Some("c@d.co"));
        m.run(|| {
            let added = add("c@d.co").unwrap();
            assert_eq!((added.id.as_str(), added.sign_in), ("claude-c-d-co", false));
            assert!(added.note.contains("signed in"), "{}", added.note);
            refresh_now();
            assert_eq!(label_of(&Config::load(), "claude-c-d-co"), "c@d.co");
        });
    }

    /// Two entries on one dir are one login: removing one must not sign the
    /// other out. One nobody is signed in to has nothing to sign out.
    #[test]
    fn a_removal_signs_out_only_its_own_login() {
        let m = Machine::new("{}");
        let two = m.home.path().join(".claude-2").display().to_string();
        config(
            &m,
            serde_json::json!({"claude_accounts": [
                {"id": "claude-2", "config_dir": two},
                {"id": "claude-3", "config_dir": two}
            ]}),
        );
        m.sign(".claude-2/.claude.json", Some("c@d.co"));
        m.run(|| {
            refresh_now();
            let removed = remove("claude-3").unwrap();
            assert_eq!(removed.sign_out, None);
            assert!(removed.note.contains("its login stays"), "{}", removed.note);
            m.sign(".claude-2/.claude.json", None);
            refresh_now();
            let removed = remove("claude-2").unwrap();
            assert_eq!(removed.sign_out, None);
            assert!(removed.note.starts_with("removed claude-2;"));
        });
    }

    #[test]
    fn the_shared_setup_never_includes_the_login_or_the_history() {
        for private in [
            ".claude.json",
            ".credentials.json",
            "projects",
            "history.jsonl",
            "sessions",
            "todos",
            "statsig",
            "shell-snapshots",
        ] {
            assert!(!SHARED_SETUP.contains(&private), "{private}");
        }
    }
}
