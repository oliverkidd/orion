//! REMOTE ACCESS: reaching this Mac's orion from your other laptops, over
//! Tailscale — what the REMOTE MACHINES screen (`machines`) reads and does.
//! [`connect`] does the next thing missing, one step a press — installs
//! Tailscale (`brew install --cask tailscale-app`, in the install modal),
//! signs you in (`tailscale up` in a terminal modal: the browser finishes
//! it), then opens System Settings at Sharing for **Remote Login**, which
//! macOS keeps for you to turn on. [`disconnect`] is `tailscale down`.
//!
//! With it on at both ends a machine is reachable from anywhere —
//! enterprise wifi included, since both ends connect out.
//!
//! How things stand is read off the key path: `tailscale status --json`
//! and a connect to port 22 ([`current`]), and a `tailscale ping` of each
//! machine on screen ([`link`]), each on a thread of its own once the last
//! reading has aged, so drawing never waits on them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::app::App;

/// The CLI inside the Tailscale app, for a Mac whose app never put
/// `tailscale` on PATH.
const APP_CLI: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";
/// System Settings at General › Sharing, where Remote Login is.
const SHARING_SETTINGS: &str = "x-apple.systempreferences:com.apple.Sharing-Settings.extension";
/// How old a reading may be before drawing it asks for another.
const FRESH_FOR: Duration = Duration::from_secs(4);
/// How old a [`Link`] may be before drawing it asks for another.
const LINK_FRESH_FOR: Duration = Duration::from_secs(20);
/// Up to three pings, stopping at the first that went direct: the first of
/// a quiet pair is often relayed while they find each other.
const PING: [&str; 5] = ["ping", "-c", "3", "--timeout", "2s"];
/// How long the CLI may take to say how things stand, and to give up on a
/// ping: each inside the time its answer stays fresh, so no two overlap.
const STATUS_BUDGET: Duration = Duration::from_secs(3);
const PING_BUDGET: Duration = Duration::from_secs(10);
/// Between looks at whether the CLI has finished.
const ASK_POLL: Duration = Duration::from_millis(20);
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
    /// When an offline one was last on the tailnet.
    pub last_seen_ms: Option<i64>,
}

impl Peer {
    /// Its name without the tailnet's: `work-mac`.
    pub fn short(&self) -> &str {
        self.name.split('.').next().unwrap_or_default()
    }
}

/// How this Mac reaches another machine on the tailnet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    /// Through Tailscale's servers, not straight to it.
    pub relayed: bool,
    /// There and back.
    pub ms: u32,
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
                    // Go's zero time, for a machine never seen, is before 1970.
                    last_seen_ms: peer["LastSeen"]
                        .as_str()
                        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                        .map(|at| at.timestamp_millis())
                        .filter(|at| *at > 0),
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

/// What `tailscale ping` printed, as the last answer in it: `pong from
/// work-mac (100.64.0.2) via DERP(lhr) in 35ms`.
fn parse_ping(out: &str) -> Option<Link> {
    let pong = out.lines().rfind(|line| line.starts_with("pong from "))?;
    let (rest, took) = pong.rsplit_once(" in ")?;
    let ms: f64 = took
        .split_whitespace()
        .next()?
        .strip_suffix("ms")?
        .parse()
        .ok()?;
    let (_, via) = rest.rsplit_once(" via ")?;
    Some(Link {
        relayed: via.starts_with("DERP") || via.starts_with("peer-relay"),
        ms: ms.round() as u32,
    })
}

/// What the CLI printed for `args`, however it exited; None for one still
/// going after `budget`, which is stopped: it waits on Tailscale's own
/// daemon, and a wedged one would leave it there for good.
fn ask(cli: &Path, args: &[&str], budget: Duration) -> Option<String> {
    use std::io::Read as _;
    let mut child = std::process::Command::new(cli)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take()?;
    let said = std::thread::spawn(move || {
        let mut said = Vec::new();
        let _ = pipe.read_to_end(&mut said);
        said
    });
    let deadline = Instant::now() + budget;
    while child.try_wait().ok()?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(ASK_POLL);
    }
    Some(String::from_utf8_lossy(&said.join().ok()?).into_owned())
}

/// Read how things stand now. Blocks on the CLI and a local connect:
/// never on the key path ([`current`] runs it on a thread).
fn read() -> Status {
    let tailscale = match cli() {
        None => Tailscale::Missing,
        Some(cli) => ask(&cli, &["status", "--json"], STATUS_BUDGET)
            .map_or(Tailscale::NotRunning, |out| parse(&out)),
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
    static TEST_LINK: std::cell::Cell<Option<Link>> = const { std::cell::Cell::new(None) };
}

/// The last reading, if there is one; a new one is started on a thread
/// when it is older than [`FRESH_FOR`] and somebody is looking, and the main
/// loop is told when it lands so what shows it redraws. Under test nothing
/// is read: this is what the test's own thread set ([`set_for_test`]).
pub fn current(app: &App) -> Option<Status> {
    if cfg!(test) {
        return test_status();
    }
    {
        let last = LAST.lock().unwrap().clone();
        let stale = last.as_ref().is_none_or(|(at, _)| at.elapsed() > FRESH_FOR);
        let start = {
            let mut reading = READING.lock().unwrap();
            let free = reading.is_none_or(|at| at.elapsed() > FRESH_FOR);
            let start = stale && free && !app.idle();
            if start {
                *reading = Some(Instant::now());
            }
            start
        };
        if start {
            let wake = app.remote_wake.clone();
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

/// When each machine was last pinged, and the answer once one came.
type Links = HashMap<String, (Instant, Option<Link>)>;
static LINKS: Mutex<Option<Links>> = Mutex::new(None);

/// How `machine` (a tailnet name or address) was last reached, None while
/// nothing has answered; a new ping is sent on a thread once the last is
/// older than [`LINK_FRESH_FOR`] and somebody is looking, and the main loop
/// told when it lands. Under test, what [`set_link_for_test`] set.
pub fn link(app: &App, machine: &str) -> Option<Link> {
    if cfg!(test) {
        return test_link();
    }
    let known = {
        let mut links = LINKS.lock().unwrap();
        let links = links.get_or_insert_default();
        let last = links.get(machine).copied();
        if let Some((asked, link)) = last {
            if asked.elapsed() < LINK_FRESH_FOR {
                return link;
            }
        }
        if app.idle() {
            return last.and_then(|(_, link)| link);
        }
        let known = last.and_then(|(_, link)| link);
        links.insert(machine.to_string(), (Instant::now(), known));
        known
    };
    let (machine, wake) = (machine.to_string(), app.remote_wake.clone());
    std::thread::spawn(move || {
        let link = cli().and_then(|cli| {
            let out = ask(&cli, &[&PING[..], &["--", &machine]].concat(), PING_BUDGET)?;
            parse_ping(&out)
        });
        let mut links = LINKS.lock().unwrap();
        if let Some(entry) = links.get_or_insert_default().get_mut(&machine) {
            entry.1 = link;
        }
        drop(links);
        if let Some(wake) = wake {
            let _ = wake.send(());
        }
    });
    known
}

/// The tailnet address this orion was reached from over ssh, None when it
/// came some other way: nothing there answers a `tailscale ping`.
pub fn ssh_client() -> Option<String> {
    if cfg!(test) {
        return Some("100.64.0.9".into());
    }
    let connection = std::env::var("SSH_CONNECTION").ok()?;
    let client = connection.split_whitespace().next()?;
    on_tailnet(client.parse().ok()?).then(|| client.to_string())
}

/// Whether `ip` is one Tailscale gives out: `100.64.0.0/10`, or its own
/// `fd7a:115c:a1e0::/48`.
fn on_tailnet(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64,
        std::net::IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

#[cfg(test)]
fn test_link() -> Option<Link> {
    TEST_LINK.with(std::cell::Cell::get)
}

#[cfg(not(test))]
fn test_link() -> Option<Link> {
    None
}

#[cfg(test)]
pub fn set_link_for_test(link: Option<Link>) {
    TEST_LINK.with(|l| l.set(link));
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

/// The next step missing, or how to use it once all is there. None when a modal took over (it says its own).
pub fn connect(app: &mut App) -> Option<String> {
    let Some(status) = current(app) else {
        return Some("Checking Tailscale… try again in a moment".into());
    };
    stale();
    match (&status.tailscale, status.remote_login) {
        (Tailscale::Missing, _) => {
            let plan = crate::install::Tools::here().tailscale_plan();
            match crate::install::run(app, &plan) {
                true => None,
                false => Some(format!(
                    "Install Tailscale from {}, then press Enter again",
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
        (Tailscale::On { .. }, true) => {
            Some("This Mac is ready: open Remote Machines on your other laptop".into())
        }
    }
}

/// `tailscale up` in a terminal modal, the app started first: it prints
/// the sign-in link and opens it, and the browser finishes it.
fn sign_in(cli: &Path) -> crate::claude_accounts::AuthCommand {
    let script = format!(
        "open -ga Tailscale 2>/dev/null; sleep 2; {} up && echo && echo 'Connected — close this to carry on in orion.'",
        orion_core::shell::single_quote(&cli.to_string_lossy())
    );
    crate::claude_accounts::AuthCommand::script("Tailscale · tailscale up", script)
}

/// `tailscale down`.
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
    "Tailscale disconnected; Enter connects it again".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNNING: &str = r#"{
        "BackendState": "Running",
        "Self": {"DNSName": "home-mac.tail1.ts.net.", "OS": "macOS"},
        "Peer": {
            "a": {"DNSName": "work-mac.tail1.ts.net.", "OS": "macOS", "Online": true, "LastSeen": "0001-01-01T00:00:00Z"},
            "b": {"DNSName": "phone.tail1.ts.net.", "OS": "iOS", "Online": true},
            "c": {"DNSName": "old-box.tail1.ts.net.", "OS": "linux", "Online": false, "LastSeen": "2026-12-28T09:00:00Z"}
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
                    online: true,
                    last_seen_ms: None,
                },
                Peer {
                    name: "old-box.tail1.ts.net".into(),
                    online: false,
                    last_seen_ms: Some(1_798_448_400_000),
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
    fn a_wedged_cli_is_given_up_on() {
        let sh = Path::new("/bin/sh");
        let quick = Duration::from_millis(200);
        assert_eq!(ask(sh, &["-c", "sleep 20"], quick), None);
        let long = "yes | head -c 200000; exit 1";
        let said = ask(sh, &["-c", long], Duration::from_secs(10)).unwrap();
        assert_eq!(said.len(), 200_000, "more than a pipe holds");
    }

    #[test]
    fn only_a_tailnet_address_is_pinged() {
        for (ip, on) in [
            ("100.64.0.9", true),
            ("100.127.255.1", true),
            ("100.128.0.1", false),
            ("192.168.1.4", false),
            ("fd7a:115c:a1e0::9", true),
            ("fe80::1", false),
        ] {
            assert_eq!(on_tailnet(ip.parse().unwrap()), on, "{ip}");
        }
    }

    #[test]
    fn a_ping_says_whether_the_way_there_is_direct() {
        let relayed = "pong from work-mac (100.64.0.2) via DERP(lhr) in 35ms\n";
        let link = parse_ping(relayed).unwrap();
        assert_eq!(
            link,
            Link {
                relayed: true,
                ms: 35
            }
        );
        // Relayed until they found each other: the last answer counts.
        let direct =
            format!("{relayed}pong from work-mac (100.64.0.2) via 10.0.0.7:41641 in 4ms\n");
        let link = parse_ping(&direct).unwrap();
        assert_eq!(
            link,
            Link {
                relayed: false,
                ms: 4
            }
        );
        let v6 = "pong from work-mac (100.64.0.2) via [2a00::7]:41641 in 12ms\n";
        assert!(!parse_ping(v6).unwrap().relayed);
        let gave_up = format!("{relayed}direct connection not established\n");
        assert!(parse_ping(&gave_up).unwrap().relayed);
        assert_eq!(parse_ping("ping \"100.64.0.2\" timed out\n"), None);
    }

    /// Each `Enter` does the next step: install, sign in, Remote Login, then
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
            assert!(note.contains("ready"), "{note}");
            set_for_test(None);
        });
    }
}
