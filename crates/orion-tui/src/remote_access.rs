//! REMOTE ACCESS: reaching this Mac's orion from your other laptops, over
//! Tailscale. Settings → Connections › REMOTE ACCESS is one status row;
//! `c` on it does the next thing missing, one step a press — installs
//! Tailscale (`brew install --cask tailscale-app`, in the install modal),
//! signs you in (`tailscale up` in a terminal modal: the browser finishes
//! it), then opens System Settings at Sharing for **Remote Login**, which
//! macOS keeps for you to turn on. `o` disconnects (`tailscale down`).
//!
//! With it on at both ends, `orion ssh <this Mac's tailnet name>` works
//! from anywhere — enterprise wifi included, since both ends connect out —
//! and the SSH hosts picker lists the Macs and Linux boxes on your tailnet.
//!
//! How things stand is read off the key path: `tailscale status --json`
//! and a connect to port 22, on a thread of their own ([`current`] kicks
//! one when the last reading is a few seconds old), so drawing the row
//! never waits on them.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::app::App;

/// The CLI inside the Tailscale app, for a Mac whose app never put
/// `tailscale` on PATH.
const APP_CLI: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";
/// System Settings at General › Sharing, where Remote Login is.
const SHARING_SETTINGS: &str = "x-apple.systempreferences:com.apple.Sharing-Settings.extension";
/// How old a reading may be before drawing the row asks for another.
const FRESH_FOR: Duration = Duration::from_secs(4);
/// How long a connect to this Mac's ssh port may take to count as on.
const SSH_PROBE: Duration = Duration::from_millis(300);

/// Tailscale on this Mac.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tailscale {
    /// Neither the app nor its CLI is here.
    Missing,
    /// Installed, but its app isn't running (the CLI can't reach it).
    NotRunning,
    /// Running, signed out.
    SignedOut,
    /// Signed in, disconnected.
    Off,
    /// Connected: this Mac's name on the tailnet and the machines it sees.
    On { name: String, peers: Vec<Peer> },
}

/// Another machine on the tailnet that could run orion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    /// Its full MagicDNS name, `work-mac.tail1234.ts.net`.
    pub name: String,
    pub online: bool,
}

/// How REMOTE ACCESS stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub tailscale: Tailscale,
    /// This Mac answers on port 22: macOS's Remote Login is on.
    pub remote_login: bool,
}

/// The `tailscale` CLI: on PATH, else the app's own.
pub fn cli() -> Option<PathBuf> {
    crate::install::which(&crate::config::search_path(), "tailscale").or_else(|| {
        let app = PathBuf::from(APP_CLI);
        (!cfg!(test) && app.is_file()).then_some(app)
    })
}

/// What `tailscale status --json` says, as [`Tailscale`]. Unreadable
/// output is an app that isn't running.
pub fn parse(json: &str) -> Tailscale {
    let Ok(status) = serde_json::from_str::<serde_json::Value>(json) else {
        return Tailscale::NotRunning;
    };
    let name = |node: &serde_json::Value| {
        node["DNSName"]
            .as_str()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_string()
    };
    match status["BackendState"].as_str().unwrap_or_default() {
        "Running" => {
            let mut peers: Vec<Peer> = status["Peer"]
                .as_object()
                .into_iter()
                .flat_map(|peers| peers.values())
                .filter(|peer| matches!(peer["OS"].as_str(), Some("macOS" | "linux")))
                .map(|peer| Peer {
                    name: name(peer),
                    online: peer["Online"].as_bool().unwrap_or(false),
                })
                .filter(|peer| !peer.name.is_empty())
                .collect();
            peers.sort_by(|a, b| b.online.cmp(&a.online).then(a.name.cmp(&b.name)));
            Tailscale::On {
                name: name(&status["Self"]),
                peers,
            }
        }
        "NeedsLogin" | "NeedsMachineAuth" => Tailscale::SignedOut,
        "Stopped" => Tailscale::Off,
        _ => Tailscale::NotRunning,
    }
}

/// Read how things stand now. Blocks on the CLI and a local connect:
/// never on the key path ([`current`] runs it on a thread).
fn read() -> Status {
    let tailscale = match cli() {
        None => Tailscale::Missing,
        Some(cli) => std::process::Command::new(cli)
            .args(["status", "--json"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .map_or(Tailscale::NotRunning, |out| {
                parse(&String::from_utf8_lossy(&out.stdout))
            }),
    };
    let remote_login = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], 22)),
        SSH_PROBE,
    )
    .is_ok();
    Status {
        tailscale,
        remote_login,
    }
}

/// The last reading and when it was taken.
static LAST: Mutex<Option<(Instant, Status)>> = Mutex::new(None);
/// When the read in flight started, if one is: a read that hangs or
/// panics stops counting after [`FRESH_FOR`].
static READING: Mutex<Option<Instant>> = Mutex::new(None);
/// Bumped by [`stale`]: a read started before it lands already stale.
static GENERATION: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    static TEST_STATUS: std::cell::RefCell<Option<Status>> = const { std::cell::RefCell::new(None) };
}

/// The last reading, if there is one; a new one is started on a thread
/// when it is older than [`FRESH_FOR`], and `wake` (the main loop's) is
/// told when it lands so the row redraws. Under test nothing is read:
/// this is what the test's own thread set ([`set_for_test`]).
pub fn current(wake: Option<&tokio::sync::mpsc::UnboundedSender<()>>) -> Option<Status> {
    if cfg!(test) {
        return test_status();
    }
    {
        let last = LAST.lock().unwrap().clone();
        let stale = last.as_ref().is_none_or(|(at, _)| at.elapsed() > FRESH_FOR);
        let start = {
            let mut reading = READING.lock().unwrap();
            let free = reading.is_none_or(|at| at.elapsed() > FRESH_FOR);
            if stale && free {
                *reading = Some(Instant::now());
            }
            stale && free
        };
        if start {
            let wake = wake.cloned();
            std::thread::spawn(move || {
                let generation = GENERATION.load(Ordering::SeqCst);
                let status = read();
                let at = match GENERATION.load(Ordering::SeqCst) == generation {
                    true => Instant::now(),
                    false => Instant::now() - FRESH_FOR * 2,
                };
                *LAST.lock().unwrap() = Some((at, status));
                *READING.lock().unwrap() = None;
                if let Some(wake) = wake {
                    let _ = wake.send(());
                }
            });
        }
        last.map(|(_, status)| status)
    }
}

#[cfg(test)]
fn test_status() -> Option<Status> {
    TEST_STATUS.with(|s| s.borrow().clone())
}

#[cfg(not(test))]
fn test_status() -> Option<Status> {
    None
}

/// Forget the last reading, so the next draw asks again: after a step
/// changed things.
fn stale() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    if let Some((at, _)) = LAST.lock().unwrap().as_mut() {
        *at = Instant::now() - FRESH_FOR * 2;
    }
}

#[cfg(test)]
pub fn set_for_test(status: Option<Status>) {
    TEST_STATUS.with(|s| *s.borrow_mut() = status);
}

/// The status row's value.
pub fn label(status: Option<&Status>) -> String {
    let Some(status) = status else {
        return "checking…".into();
    };
    match (&status.tailscale, status.remote_login) {
        (Tailscale::Missing, _) => "off · Tailscale isn't installed (c installs it)".into(),
        (Tailscale::NotRunning, _) => "off · Tailscale isn't running (c starts it)".into(),
        (Tailscale::SignedOut, _) => "off · signed out of Tailscale (c signs in)".into(),
        (Tailscale::Off, _) => "off · Tailscale is disconnected (c connects)".into(),
        (Tailscale::On { .. }, false) => "almost · Remote Login is off (c opens it)".into(),
        (Tailscale::On { name, .. }, true) => format!("on · {name}"),
    }
}

/// `c` on the row: the next step missing, or how to use it once all is
/// there. None when a modal took over (it says its own).
pub fn connect(app: &mut App) -> Option<String> {
    let Some(status) = current(app.remote_wake.as_ref()) else {
        return Some("Checking Tailscale… press c again in a moment".into());
    };
    stale();
    match (&status.tailscale, status.remote_login) {
        (Tailscale::Missing, _) => {
            let plan = crate::install::Tools::here().tailscale_plan();
            match crate::install::run(app, &plan) {
                true => None,
                false => Some(format!(
                    "Install Tailscale from {}, then press c again",
                    plan.link
                )),
            }
        }
        (Tailscale::NotRunning | Tailscale::SignedOut | Tailscale::Off, _) => {
            let Some(cli) = cli() else {
                return Some("Tailscale's CLI isn't on this Mac — reinstall Tailscale".into());
            };
            let started = crate::claude_accounts::run(app, sign_in(&cli));
            (!started).then(|| "Couldn't open a terminal for `tailscale up`".into())
        }
        (Tailscale::On { .. }, false) => {
            crate::open_url::open_system_settings(SHARING_SETTINGS);
            Some(
                "Turn on Remote Login in System Settings (Sharing), so your other laptops can \
                 reach this Mac"
                    .into(),
            )
        }
        (Tailscale::On { name, .. }, true) => Some(format!(
            "Remote access is on: from another laptop on your tailnet, `orion ssh {name}` \
             (SSH hosts in the palette lists it). Keep this Mac awake while you're away"
        )),
    }
}

/// `tailscale up` in a terminal modal, the app started first: it prints
/// the sign-in link and opens it, and the browser finishes it.
fn sign_in(cli: &std::path::Path) -> crate::claude_accounts::AuthCommand {
    let script = format!(
        "open -ga Tailscale 2>/dev/null; sleep 2; {} up && echo && echo 'Connected — back in orion, press c again.'",
        orion_core::shell::single_quote(&cli.to_string_lossy())
    );
    crate::claude_accounts::AuthCommand {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script],
        env: Vec::new(),
        cwd: orion_core::env::home_dir().unwrap_or_else(|| PathBuf::from("/")),
        title: "Tailscale · tailscale up".into(),
    }
}

/// `o` on the row: `tailscale down`.
pub fn disconnect() -> String {
    let Some(cli) = cli() else {
        return "Tailscale isn't installed".into();
    };
    if !cfg!(test) {
        // Its own thread: the CLI waits on the app, never the key path.
        std::thread::spawn(move || {
            let _ = std::process::Command::new(cli)
                .arg("down")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            stale();
        });
    }
    stale();
    "Tailscale disconnected; c connects it again".into()
}

/// The machines on your tailnet that `orion ssh` could reach, as SSH
/// hosts picker rows after the ones you used, online first: none already
/// in `known`.
pub fn tailnet_hosts(
    status: Option<&Status>,
    known: &[crate::hosts::HostEntry],
) -> Vec<crate::hosts::HostEntry> {
    let Some(Status {
        tailscale: Tailscale::On { peers, .. },
        ..
    }) = status
    else {
        return Vec::new();
    };
    peers
        .iter()
        .filter(|peer| peer.online)
        .filter(|peer| {
            let short = peer.name.split('.').next().unwrap_or_default();
            !known.iter().any(|k| {
                let host = k.host.rsplit('@').next().unwrap_or_default();
                host == peer.name || host == short
            })
        })
        .map(|peer| crate::hosts::HostEntry {
            host: peer.name.clone(),
            path: None,
            last_used_ms: 0,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNNING: &str = r#"{
        "BackendState": "Running",
        "Self": {"DNSName": "home-mac.tail1.ts.net.", "OS": "macOS"},
        "Peer": {
            "a": {"DNSName": "work-mac.tail1.ts.net.", "OS": "macOS", "Online": true},
            "b": {"DNSName": "phone.tail1.ts.net.", "OS": "iOS", "Online": true},
            "c": {"DNSName": "old-box.tail1.ts.net.", "OS": "linux", "Online": false}
        }
    }"#;

    #[test]
    fn status_reads_each_state_and_the_machines_that_could_run_orion() {
        let Tailscale::On { name, peers } = parse(RUNNING) else {
            panic!("running");
        };
        assert_eq!(name, "home-mac.tail1.ts.net");
        assert_eq!(
            peers,
            [
                Peer {
                    name: "work-mac.tail1.ts.net".into(),
                    online: true
                },
                Peer {
                    name: "old-box.tail1.ts.net".into(),
                    online: false
                },
            ]
        );
        assert_eq!(
            parse(r#"{"BackendState": "NeedsLogin"}"#),
            Tailscale::SignedOut
        );
        assert_eq!(parse(r#"{"BackendState": "Stopped"}"#), Tailscale::Off);
        assert_eq!(parse("failed to connect"), Tailscale::NotRunning);
    }

    #[test]
    fn the_row_says_the_next_step() {
        let on = |remote_login| Status {
            tailscale: parse(RUNNING),
            remote_login,
        };
        assert_eq!(label(None), "checking…");
        assert_eq!(label(Some(&on(true))), "on · home-mac.tail1.ts.net");
        assert!(label(Some(&on(false))).contains("Remote Login is off"));
        let missing = Status {
            tailscale: Tailscale::Missing,
            remote_login: false,
        };
        assert!(label(Some(&missing)).contains("c installs it"));
    }

    /// Each `c` does the next step: install, sign in, Remote Login, then
    /// says how to connect. One test: the reading is process-wide.
    #[test]
    fn connect_does_the_next_missing_step() {
        let dir = tempfile::tempdir().unwrap();
        for tool in ["brew", "tailscale"] {
            std::fs::write(dir.path().join(tool), "#!/bin/sh\n").unwrap();
        }
        let path = std::env::join_paths([dir.path()]).unwrap();
        crate::config::with_search_path(path, || {
            let mut app = App::new();
            let mut step = |tailscale, remote_login| {
                set_for_test(Some(Status {
                    tailscale,
                    remote_login,
                }));
                connect(&mut app)
            };
            assert_eq!(step(Tailscale::Missing, false), None);
            let ran = crate::install::take_ran();
            assert_eq!(ran[0].args, ["install", "--cask", "tailscale-app"]);

            assert_eq!(step(Tailscale::SignedOut, false), None);
            let ran = crate::claude_accounts::take_ran();
            assert!(ran[0].args[1].contains("/tailscale' up"), "{ran:?}");

            let note = step(parse(RUNNING), false).unwrap();
            assert!(note.contains("Remote Login"), "{note}");
            assert_eq!(
                crate::open_url::take_opened(),
                [SHARING_SETTINGS.to_string()]
            );

            let note = step(parse(RUNNING), true).unwrap();
            assert!(note.contains("orion ssh home-mac.tail1.ts.net"), "{note}");
            set_for_test(None);
        });
    }

    #[test]
    fn the_hosts_picker_gets_the_online_machines_not_already_listed() {
        let status = Status {
            tailscale: parse(RUNNING),
            remote_login: true,
        };
        let known = [crate::hosts::HostEntry {
            host: "me@work-mac.tail1.ts.net".into(),
            path: None,
            last_used_ms: 5,
        }];
        assert!(tailnet_hosts(Some(&status), &known).is_empty());
        let hosts = tailnet_hosts(Some(&status), &[]);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].host, "work-mac.tail1.ts.net");
        assert!(tailnet_hosts(None, &[]).is_empty());
    }
}
