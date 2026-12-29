//! `orion ssh HOST [PATH]`: open orion on a remote machine.
//!
//! Runs `ssh -t HOST <cmd>` so the remote TUI renders in this terminal: typed
//! in a shell it takes this process over ([`run_ssh`]), and from the Remote
//! Machines screen orion waits and comes back ([`visit`]). The
//! remote command installs orion via the published install script when it
//! isn't on the remote PATH, then launches it.
//!
//! Quoting: sshd hands the command string to the user's login shell, which
//! may be bash, zsh, or fish. The script below is a fixed constant with no
//! single quotes, backslashes, or newlines, wrapped once in '...'; user input
//! (install URL, start dir, this machine's name) is passed only as positional parameters, each
//! POSIX-single-quoted. csh/tcsh login shells are the one unsupported case.

use anyhow::{bail, Context, Result};
use orion_core::shell::single_quote;
use orion_tui::hosts::HostEntry;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Runs under `sh -c` on the remote: $1 = install URL, $2 = start dir
/// (empty is the remote $HOME), $3 = the machine to go back to (empty when
/// a shell is), as ORION_SSH_FROM. It first leaves a usable
/// `orion` on the remote PATH, installing it when there is none.
const REMOTE_SCRIPT: &str = concat!(
    // sshd hands a remote command a bare PATH — no login shell runs, so
    // nothing the user configured applies. Prepend install.sh's default
    // ORION_INSTALL_DIR, and append both Homebrew prefixes: on a macOS
    // remote that is the only place a brew-installed orion lives.
    "export PATH=\"$HOME/.local/bin:$PATH:/opt/homebrew/bin:/usr/local/bin\"; ",
    "if ! command -v orion >/dev/null 2>&1; then ",
    "command -v curl >/dev/null 2>&1 || { ",
    "echo \"orion: curl is required on the remote to install orion\" >&2; exit 127; }; ",
    "echo \"orion not found on remote; installing...\" >&2; ",
    "curl -fsSL \"$1\" | sh || exit 1; ",
    "fi; ",
    "cd -- \"${2:-$HOME}\" || exit 1; ",
    "if [ -n \"$3\" ]; then export ORION_SSH_FROM=\"$3\"; fi; ",
    "exec orion"
);

pub fn run_ssh(host: &str, path: Option<&str>) -> Result<()> {
    // exec: ssh owns the tty from here and its exit status propagates
    // natively. Only returns on failure.
    let err = ssh(host, path, None).exec();
    if err.kind() == std::io::ErrorKind::NotFound {
        bail!("ssh not found on PATH — orion ssh requires the OpenSSH client");
    }
    Err(err).context("failed to exec ssh")
}

/// Open orion on `entry`'s machine and return when it ends. A connection
/// that failed or dropped is left on screen until Enter, since the orion
/// that opens next would draw over why.
pub fn visit(entry: &HostEntry) {
    eprintln!("orion: connecting to {}…", entry.address());
    let from = orion_core::host::hostname();
    let mut cmd = ssh(&entry.host, entry.path.as_deref(), Some(&from));
    let why = match orion_tui::run_attached(&mut cmd) {
        Ok(status) => match status.code() {
            // `None`: stopped with ^C while it connected.
            Some(0) | None => return,
            Some(_) => format!("the connection to {} ended", entry.address()),
        },
        Err(err) => format!("couldn't run ssh: {err:#}"),
    };
    eprint!("\norion: {why}. Press Enter to go back to orion on {from}. ");
    let _ = std::io::stdin().read_line(&mut String::new());
}

/// The ssh that opens orion on `host`, remembered for the Remote Machines
/// screen whether or not it connects.
fn ssh(host: &str, path: Option<&str>, from: Option<&str>) -> Command {
    orion_tui::hosts::record(host, path);
    let remote = remote_command(&crate::upgrade::install_url(), path, from);
    let mut cmd = Command::new("ssh");
    cmd.args(["-t", "--", host, &remote]);
    cmd
}

fn remote_command(install_url: &str, path: Option<&str>, from: Option<&str>) -> String {
    format!(
        "sh -c '{REMOTE_SCRIPT}' orion-ssh {} {} {}",
        single_quote(install_url),
        single_quote(path.unwrap_or_default()),
        single_quote(from.unwrap_or_default()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://example.com/install.sh";

    #[test]
    fn script_survives_single_quoting() {
        // The whole scheme rests on the script needing no escaping inside
        // '...' under any login shell.
        assert!(!REMOTE_SCRIPT.contains('\''));
        assert!(!REMOTE_SCRIPT.contains('\\'));
        assert!(!REMOTE_SCRIPT.contains('\n'));
    }

    #[test]
    fn what_was_typed_reaches_the_script_quoted() {
        let cmd = remote_command(URL, None, None);
        assert!(cmd.ends_with("orion-ssh 'https://example.com/install.sh' '' ''"));
        let cmd = remote_command(URL, Some("/srv/my repo"), Some("home-mac"));
        assert!(cmd.ends_with(" '/srv/my repo' 'home-mac'"));
        let cmd = remote_command(URL, Some("/tmp/it's here"), None);
        assert!(cmd.ends_with(" '/tmp/it'\\''s here' ''"));
    }

    /// The whole command through a shell, a fake orion at the far end: it
    /// starts in the folder asked for (or home), and knows where it was
    /// opened from only when a machine opened it.
    #[test]
    fn the_far_side_starts_where_asked_and_knows_where_from() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let orion = bin.join("orion");
        std::fs::write(&orion, "#!/bin/sh\npwd -P\necho \"from:$ORION_SSH_FROM\"\n").unwrap();
        std::fs::set_permissions(&orion, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dir = home.path().join("my repo");
        std::fs::create_dir(&dir).unwrap();
        let run = |path: Option<&str>, from: Option<&str>| {
            let out = Command::new("/bin/sh")
                .args(["-c", &remote_command(URL, path, from)])
                .env("HOME", home.path())
                .env_remove("ORION_SSH_FROM")
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        let real = |p: &std::path::Path| p.canonicalize().unwrap().display().to_string();
        assert_eq!(run(None, None), format!("{}\nfrom:\n", real(home.path())));
        assert_eq!(
            run(Some(dir.to_str().unwrap()), Some("home-mac")),
            format!("{}\nfrom:home-mac\n", real(&dir))
        );
    }
}
