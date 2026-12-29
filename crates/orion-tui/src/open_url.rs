//! Handing things to macOS's open(1): the one place orion runs it for a
//! link or an app.
//!
//! A link opens in the browser its account's **Open links in** row picks
//! (`harnesses.<id>.browser`): a link from a session's pane, or from a row
//! that belongs to a session, passes that session's account; every other
//! link passes none and opens in the system's default browser. A link for
//! one of Safari's profiles goes over AppleScript instead
//! ([`crate::safari_profile`]), and through open(1) only when that fails.

use crate::safari_profile::Miss;
use crate::view_jobs::{Answer, Jobs};
use orion_core::harness::LinkBrowser;

/// One browser **Open links in** steps through, after `default`.
struct Browser {
    /// What the row shows and the config stores (`harnesses.<id>.browser.app`).
    name: &'static str,
    /// The app `open -a` names, and its bundle in an Applications folder
    /// (`<app>.app`).
    app: &'static str,
    /// How it opens a profile — None for a browser orion can't ask for one.
    profile: Option<Profile>,
    /// Homebrew's cask for it — None for Safari, which comes with macOS —
    /// and its download page, for `i` on a browser that isn't installed.
    cask: Option<(&'static str, &'static str)>,
}

/// How a browser is asked for one of its profiles.
#[derive(Clone, Copy)]
enum Profile {
    /// On its command line: the arguments, by the profile's name.
    Args(fn(&str) -> Vec<String>),
    /// Over AppleScript ([`crate::safari_profile`]).
    Safari,
}

/// Chromium's profile flag, which every browser built on it takes.
fn chromium_profile(p: &str) -> Vec<String> {
    vec![format!("--profile-directory={p}")]
}

/// Firefox's profile flag, which Zen, built on it, takes too.
fn firefox_profile(p: &str) -> Vec<String> {
    vec!["-P".into(), p.into()]
}

const BROWSERS: &[Browser] = &[
    Browser {
        name: "Safari",
        app: "Safari",
        profile: Some(Profile::Safari),
        cask: None,
    },
    Browser {
        name: "Chrome",
        app: "Google Chrome",
        profile: Some(Profile::Args(chromium_profile)),
        cask: Some(("google-chrome", "https://www.google.com/chrome/")),
    },
    Browser {
        name: "Firefox",
        app: "Firefox",
        profile: Some(Profile::Args(firefox_profile)),
        cask: Some(("firefox", "https://www.mozilla.org/firefox/")),
    },
    Browser {
        name: "Brave",
        app: "Brave Browser",
        profile: Some(Profile::Args(chromium_profile)),
        cask: Some(("brave-browser", "https://brave.com/download/")),
    },
    Browser {
        name: "Edge",
        app: "Microsoft Edge",
        profile: Some(Profile::Args(chromium_profile)),
        cask: Some(("microsoft-edge", "https://www.microsoft.com/edge/download")),
    },
    Browser {
        name: "Vivaldi",
        app: "Vivaldi",
        profile: Some(Profile::Args(chromium_profile)),
        cask: Some(("vivaldi", "https://vivaldi.com/download/")),
    },
    Browser {
        name: "Zen",
        app: "Zen",
        profile: Some(Profile::Args(firefox_profile)),
        cask: Some(("zen", "https://zen-browser.app/download/")),
    },
    Browser {
        name: "Opera",
        app: "Opera",
        profile: None,
        cask: Some(("opera", "https://www.opera.com/download")),
    },
    Browser {
        name: "Arc",
        app: "Arc",
        profile: None,
        cask: Some(("arc", "https://arc.net")),
    },
];

/// What **Open links in** says, and stores, for the system's own browser.
pub const DEFAULT: &str = "default";

/// The values **Open links in**'s ←/→ steps through: `default`, the
/// browsers this Mac has, then the ones it doesn't — each of those a row
/// `i` installs.
pub fn choices() -> Vec<String> {
    let (here, missing): (Vec<&Browser>, Vec<&Browser>) =
        BROWSERS.iter().partition(|b| is_installed(b));
    std::iter::once(DEFAULT)
        .chain(here.into_iter().chain(missing).map(|b| b.name))
        .map(String::from)
        .collect()
}

/// Whether `browser`'s app is in an Applications folder — the system's or
/// the user's. Safari comes with macOS. A test has only Safari, plus what
/// it names ([`with_installed`]).
fn is_installed(browser: &Browser) -> bool {
    if browser.cask.is_none() {
        return true;
    }
    #[cfg(test)]
    return INSTALLED.with(|names| names.borrow().contains(&browser.name));
    #[cfg(not(test))]
    {
        let bundle = format!("{}.app", browser.app);
        std::iter::once(std::path::PathBuf::from("/"))
            .chain(orion_core::env::home_dir())
            .any(|root| root.join("Applications").join(&bundle).is_dir())
    }
}

/// Whether the browser **Open links in** stores as `name` is on this Mac:
/// None for a name that isn't one of orion's browsers (an app typed by
/// name, or a CLI).
pub fn installed(name: &str) -> Option<bool> {
    known(name).map(is_installed)
}

/// How the browser stored as `name` gets onto this Mac, when it isn't
/// there: its Homebrew cask, and its download page. None for one that is
/// installed, or that orion doesn't know.
pub fn missing_cask(name: &str) -> Option<(&'static str, &'static str, &'static str)> {
    let browser = known(name)?;
    let (cask, link) = browser.cask?;
    (!is_installed(browser)).then_some((browser.name, cask, link))
}

/// The browser stored, or typed, as `app`: by orion's name for it
/// (`Brave`) or its app's (`Brave Browser`), in any case.
fn known(app: &str) -> Option<&'static Browser> {
    let app = app.trim();
    BROWSERS
        .iter()
        .find(|b| b.name.eq_ignore_ascii_case(app) || b.app.eq_ignore_ascii_case(app))
}

/// The row's value for a stored choice: `default`, `Chrome`, or
/// `Chrome · Profile 1` — with `· not installed` after a browser this Mac
/// doesn't have, and `· needs Accessibility` after a Safari profile while
/// orion may not open its window.
pub fn label(browser: Option<&LinkBrowser>) -> String {
    let Some(LinkBrowser { app, profile }) = browser else {
        return DEFAULT.into();
    };
    let mut label = app.clone();
    if let Some(p) = profile {
        label.push_str(&format!(" · {p}"));
    }
    if installed(app) == Some(false) {
        label.push_str(" · not installed");
    }
    if needs_accessibility(browser) {
        label.push_str(" · needs Accessibility");
    }
    label
}

/// Whether links for `browser` want macOS's ACCESSIBILITY permission and
/// orion hasn't got it: a Safari profile, whose window it may have to open.
pub fn needs_accessibility(browser: Option<&LinkBrowser>) -> bool {
    matches!(opening("", browser), Opening::SafariProfile { .. })
        && !crate::accessibility::granted()
}

/// What the row's prompt holds for a stored choice: the browser, then the
/// profile after a space, as it is typed.
pub fn typed(browser: Option<&LinkBrowser>) -> String {
    match browser {
        None => String::new(),
        Some(LinkBrowser { app, profile }) => match profile {
            Some(p) => format!("{app} {p}"),
            None => app.clone(),
        },
    }
}

/// Read the row's prompt: empty or `default` is the system's browser; a
/// known browser's name, or its app's (`Brave Browser`), may be followed
/// by a profile (`Chrome Profile 1`, `firefox work`); anything else is an
/// app's name, whole, for `open -a`.
pub fn parse(text: &str) -> Option<LinkBrowser> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case(DEFAULT) {
        return None;
    }
    // The longest name the text starts with, as a whole word: `Brave
    // Browser work` is Brave's app, then a profile.
    let lower = text.to_ascii_lowercase();
    let found = BROWSERS
        .iter()
        .flat_map(|b| [(b, b.app), (b, b.name)])
        .filter(|(_, word)| {
            let word = word.to_ascii_lowercase();
            lower == word || lower.starts_with(&format!("{word} "))
        })
        .max_by_key(|(_, word)| word.len());
    let Some((browser, word)) = found else {
        return Some(LinkBrowser {
            app: text.into(),
            profile: None,
        });
    };
    let rest = text[word.len()..].trim();
    Some(LinkBrowser {
        app: browser.name.into(),
        profile: (!rest.is_empty()).then(|| rest.to_string()),
    })
}

/// How a link gets opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opening {
    /// open(1), with these arguments.
    Open(Vec<String>),
    /// In one of Safari's profiles; in Safari the plain way when that
    /// can't be done.
    SafariProfile { profile: String, url: String },
}

impl Opening {
    /// Open the link and wait for it: whether it opened. `orion open-link`
    /// is a one-shot the CLI waits on, so unlike a click it can wait to
    /// learn, and say so with its exit status.
    pub(crate) fn run(&self) -> bool {
        match self {
            Self::Open(args) => run_open(args),
            Self::SafariProfile { profile, url } => open_in_safari(profile, url).0,
        }
    }

    /// Open the link without holding the loop: true once it is under way.
    /// A Safari profile that couldn't be reached says why in the footer,
    /// through `jobs`.
    fn start(self, jobs: Option<&Jobs>) -> bool {
        let (profile, url) = match self {
            Self::Open(args) => {
                let mut open = std::process::Command::new("open");
                open.args(args);
                return spawn_and_reap(open, "open url");
            }
            Self::SafariProfile { profile, url } => (profile, url),
        };
        let work = move || {
            let (opened, miss) = open_in_safari(&profile, &url);
            let miss = miss?;
            Some(Answer::Flash(if opened {
                miss.flash(&profile)
            } else {
                format!("couldn't open {url}")
            }))
        };
        match jobs {
            Some(jobs) => jobs.run_detached(work),
            None => drop(std::thread::spawn(work)),
        }
        true
    }
}

/// Open `url` in Safari's `profile`, or in Safari the plain way: whether it
/// opened, and why not in the profile.
fn open_in_safari(profile: &str, url: &str) -> (bool, Option<Miss>) {
    match crate::safari_profile::open(profile, url) {
        Ok(()) => (true, None),
        Err(miss) => {
            let opened = run_open(&in_app("Safari", url));
            if miss == Miss::NoAccessibility {
                crate::accessibility::ask_for_a_link();
            }
            (opened, Some(miss))
        }
    }
}

/// open(1)'s arguments for `url` in `app`, with no profile asked for.
fn in_app(app: &str, url: &str) -> Vec<String> {
    vec!["-a".into(), app.into(), url.into()]
}

/// How `url` opens in `browser`: plain `open <url>` for the default; `open
/// -a <App> <url>` for a browser; and, for a profile, `open -na <App>
/// --args <flags> <url>` — `--args` reaches only an app being launched, so
/// `-n` launches one, which hands the URL to the running browser under that
/// profile — or, in Safari, a script. A profile on a browser orion can't
/// ask for one (Opera, Arc, an app typed by name) is ignored.
pub fn opening(url: &str, browser: Option<&LinkBrowser>) -> Opening {
    let Some(choice) = browser else {
        return Opening::Open(vec![url.into()]);
    };
    let found = known(&choice.app);
    let app = found.map_or(choice.app.as_str(), |b| b.app);
    let name = choice.profile.as_deref().map_or("", str::trim);
    match found.and_then(|b| b.profile).filter(|_| !name.is_empty()) {
        Some(Profile::Args(flags)) => {
            let mut args = vec!["-na".into(), app.into(), "--args".into()];
            args.extend(flags(name));
            args.push(url.into());
            Opening::Open(args)
        }
        Some(Profile::Safari) => Opening::SafariProfile {
            profile: name.into(),
            url: url.into(),
        },
        None => Opening::Open(in_app(app, url)),
    }
}

/// Open `url` in the browser account `account`'s **Open links in** picks
/// — the default browser with no account, or none picked. The scheme
/// allowlist is defense in depth: the link scanner only ever produces
/// http(s) URLs, but the text comes from untrusted PTY output.
pub(crate) fn open_url(url: &str, account: Option<&str>) -> bool {
    open_url_saying(url, account, None)
}

/// [`open_url`], with what the footer should say once the browser has
/// answered landing through `jobs`.
pub(crate) fn open_url_saying(url: &str, account: Option<&str>, jobs: Option<&Jobs>) -> bool {
    if !is_web(url) {
        return false;
    }
    if cfg!(test) {
        #[cfg(test)]
        OPENED.with(|opened| {
            opened
                .borrow_mut()
                .push((url.to_string(), account.map(String::from)))
        });
        return true;
    }
    account_opening(url, account, crate::config::Config::load).start(jobs)
}

/// Open a System Settings pane (an `x-apple.systempreferences:` URL):
/// not a web link, so no browser choice applies.
pub(crate) fn open_system_settings(url: &str) -> bool {
    if !url.starts_with("x-apple.systempreferences:") {
        return false;
    }
    if cfg!(test) {
        #[cfg(test)]
        OPENED.with(|opened| opened.borrow_mut().push((url.to_string(), None)));
        return true;
    }
    let mut open = std::process::Command::new("open");
    open.arg(url);
    spawn_and_reap(open, "open system settings")
}

/// An http(s) link — the only kind a browser choice applies to.
fn is_web(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// How `url` opens in the browser account `account`'s **Open links in**
/// picks: [`opening`] over the config `load` reads, which it reads only for
/// an account.
fn account_opening(
    url: &str,
    account: Option<&str>,
    load: impl FnOnce() -> crate::config::Config,
) -> Opening {
    let cfg = account.map(|_| load());
    let browser = cfg
        .as_ref()
        .zip(account)
        .and_then(|(cfg, id)| cfg.link_browser(id));
    opening(url, browser)
}

/// `orion open-link <url>`: what a session's CLI runs, through `BROWSER`
/// and the daemon's LINK SHIM, to open a link itself — a newly published
/// Artifact, an OAuth sign-in. `agent` is the session it runs in (its
/// `ORION_AGENT_ID`) and `account` finds the account that session runs
/// on; the link then opens as a click in its pane does, in that account's
/// **Open links in**. No session, one orion can't find, no browser
/// picked, or a link that isn't http(s), is plain `open <url>` — what the
/// CLI would have run itself. `open` opens it ([`Opening::run`]) and says
/// whether it succeeded.
pub(crate) fn open_link(
    url: &str,
    agent: Option<&str>,
    account: impl FnOnce(&str) -> Option<String>,
    load: impl FnOnce() -> crate::config::Config,
    open: impl FnOnce(&Opening) -> bool,
) -> bool {
    let opening = if is_web(url) {
        let account = agent.and_then(account);
        account_opening(url, account.as_deref(), load)
    } else {
        Opening::Open(vec![url.to_string()])
    };
    open(&opening)
}

/// Run open(1) with `args` and wait for it: whether LaunchServices took
/// the link.
pub(crate) fn run_open(args: &[String]) -> bool {
    use std::process::Stdio;
    std::process::Command::new("open")
        .args(args)
        .stdin(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The account a session's links open for: the registry id its harness
/// goes by (`claude`, `claude-work`, `codex`).
pub fn account_of(agent: &orion_core::Agent) -> String {
    orion_core::harness::registry_id(agent.kind, agent.custom_harness.as_deref()).to_string()
}

/// `open -a <bundle> <path>`: whether LaunchServices took the hand-off.
pub(crate) fn open_in_app(bundle: &std::path::Path, path: &std::path::Path) -> bool {
    if cfg!(test) {
        return true;
    }
    let mut open = std::process::Command::new("open");
    open.arg("-a").arg(bundle).arg(path);
    spawn_and_reap(open, "open in app")
}

#[cfg(test)]
thread_local! {
    static INSTALLED: std::cell::RefCell<Vec<&'static str>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `f` with the browsers `names` installed, as well as Safari.
#[cfg(test)]
pub(crate) fn with_installed<T>(names: &[&'static str], f: impl FnOnce() -> T) -> T {
    let prev = INSTALLED.with(|cell| cell.replace(names.to_vec()));
    let out = f();
    INSTALLED.with(|cell| cell.replace(prev));
    out
}

#[cfg(test)]
thread_local! {
    static OPENED: std::cell::RefCell<Vec<(String, Option<String>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The URLs [`open_url`] handed the browser on this test's thread, taken.
#[cfg(test)]
pub(crate) fn take_opened() -> Vec<String> {
    take_opened_as().into_iter().map(|(url, _)| url).collect()
}

/// [`take_opened`], each URL with the account it was opened for.
#[cfg(test)]
pub(crate) fn take_opened_as() -> Vec<(String, Option<String>)> {
    OPENED.with(|opened| std::mem::take(&mut *opened.borrow_mut()))
}

/// Start `command` and let it finish on its own: true once it is running.
/// `open` spends 50 to 150 ms talking to LaunchServices before it exits,
/// and the key that asked for a browser tab used to spend them with it —
/// the loop frozen, the flash unpainted. Whether it then succeeds is not
/// something the keypress can wait to learn; a failure is logged, and the reaper thread is what keeps the
/// child from lingering as a zombie.
fn spawn_and_reap(mut command: std::process::Command, what: &'static str) -> bool {
    use std::process::Stdio;
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    std::thread::spawn(move || match child.wait() {
        Ok(status) if !status.success() => tracing::warn!(what, %status, "open failed"),
        Err(err) => tracing::warn!(what, %err, "open not reaped"),
        Ok(_) => {}
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(app: &str, profile: Option<&str>) -> LinkBrowser {
        LinkBrowser {
            app: app.into(),
            profile: profile.map(String::from),
        }
    }

    const URL: &str = "https://example.com/a?b=c";

    /// The command line each browser, with and without a profile, opens a
    /// link with.
    #[test]
    fn each_browser_and_profile_has_its_command_line() {
        let cases: &[(Option<LinkBrowser>, &[&str])] = &[
            (None, &[URL]),
            (Some(pick("Safari", None)), &["-a", "Safari", URL]),
            (Some(pick("Chrome", None)), &["-a", "Google Chrome", URL]),
            (Some(pick("Firefox", None)), &["-a", "Firefox", URL]),
            (Some(pick("Arc", None)), &["-a", "Arc", URL]),
            (Some(pick("Brave", None)), &["-a", "Brave Browser", URL]),
            (Some(pick("Edge", None)), &["-a", "Microsoft Edge", URL]),
            (
                Some(pick("Vivaldi", Some("Profile 3"))),
                &[
                    "-na",
                    "Vivaldi",
                    "--args",
                    "--profile-directory=Profile 3",
                    URL,
                ],
            ),
            (
                Some(pick("Zen", Some("work"))),
                &["-na", "Zen", "--args", "-P", "work", URL],
            ),
            (Some(pick("Opera", Some("x"))), &["-a", "Opera", URL]),
            (
                Some(pick("Chrome", Some("Profile 1"))),
                &[
                    "-na",
                    "Google Chrome",
                    "--args",
                    "--profile-directory=Profile 1",
                    URL,
                ],
            ),
            (
                Some(pick("Firefox", Some("work"))),
                &["-na", "Firefox", "--args", "-P", "work", URL],
            ),
            (Some(pick("Safari", Some("  "))), &["-a", "Safari", URL]),
            // No profile orion can ask for: it is ignored.
            (Some(pick("Arc", Some("x"))), &["-a", "Arc", URL]),
            // A stored name in another case still finds its app.
            (Some(pick("chrome", None)), &["-a", "Google Chrome", URL]),
            // An app typed by name goes to `open -a` as it is.
            (Some(pick("SigmaOS", Some("x"))), &["-a", "SigmaOS", URL]),
            // A choice stored by its app's name still finds its profile flag.
            (
                Some(pick("Brave Browser", Some("x"))),
                &[
                    "-na",
                    "Brave Browser",
                    "--args",
                    "--profile-directory=x",
                    URL,
                ],
            ),
            (
                Some(pick("Chrome", Some("  "))),
                &["-a", "Google Chrome", URL],
            ),
        ];
        for (browser, want) in cases {
            let want = Opening::Open(want.iter().map(|arg| arg.to_string()).collect());
            assert_eq!(opening(URL, browser.as_ref()), want, "{browser:?}");
        }
        assert_eq!(
            opening(URL, Some(&pick("safari", Some(" Home (Test) ")))),
            Opening::SafariProfile {
                profile: "Home (Test)".into(),
                url: URL.into(),
            },
            "Safari has no flag: a script opens its profiles"
        );
    }

    #[test]
    fn the_prompt_reads_a_browser_then_a_profile() {
        assert_eq!(parse(""), None);
        assert_eq!(parse(" Default "), None);
        assert_eq!(parse("safari"), Some(pick("Safari", None)));
        assert_eq!(
            parse("Chrome Profile 1"),
            Some(pick("Chrome", Some("Profile 1")))
        );
        assert_eq!(parse("firefox  work "), Some(pick("Firefox", Some("work"))));
        assert_eq!(
            parse("Safari Home (Test)"),
            Some(pick("Safari", Some("Home (Test)")))
        );
        assert_eq!(parse("Brave Browser"), Some(pick("Brave", None)));
        assert_eq!(
            parse("brave browser Profile 2"),
            Some(pick("Brave", Some("Profile 2")))
        );
        assert_eq!(parse("Microsoft Edge"), Some(pick("Edge", None)));
        assert_eq!(
            parse("Zenith"),
            Some(pick("Zenith", None)),
            "a whole word only"
        );
        assert_eq!(parse("SigmaOS"), Some(pick("SigmaOS", None)));
        // What the row shows, typed back, is what it stored.
        for stored in [pick("Chrome", Some("Profile 1")), pick("Arc", None)] {
            assert_eq!(parse(&typed(Some(&stored))), Some(stored));
        }
        with_installed(&["Chrome"], || {
            assert_eq!(
                label(Some(&pick("Chrome", Some("Profile 1")))),
                "Chrome · Profile 1"
            )
        });
        assert_eq!(label(None), "default");
    }

    /// ←/→ step the browsers this Mac has first, then the ones it doesn't,
    /// which the row marks and `i` installs by their cask.
    #[test]
    fn installed_browsers_come_first_and_missing_ones_say_so() {
        with_installed(&["Firefox", "Brave"], || {
            assert_eq!(
                choices(),
                [
                    "default", "Safari", "Firefox", "Brave", "Chrome", "Edge", "Vivaldi", "Zen",
                    "Opera", "Arc"
                ]
            );
            assert_eq!(label(Some(&pick("Brave", Some("Work")))), "Brave · Work");
            assert_eq!(label(Some(&pick("Safari", None))), "Safari");
            assert_eq!(label(Some(&pick("Safari", Some("Work")))), "Safari · Work");
            crate::accessibility::without(|| {
                assert_eq!(label(Some(&pick("Safari", None))), "Safari");
                assert_eq!(
                    label(Some(&pick("Safari", Some("Work")))),
                    "Safari · Work · needs Accessibility"
                );
            });
            assert_eq!(
                label(Some(&pick("Edge", Some("Profile 2")))),
                "Edge · Profile 2 · not installed"
            );
            // An app typed by name is the user's word; orion can't tell.
            assert_eq!(label(Some(&pick("Orion", None))), "Orion");
            assert_eq!(installed("Orion"), None);

            assert_eq!(
                missing_cask("vivaldi"),
                Some(("Vivaldi", "vivaldi", "https://vivaldi.com/download/"))
            );
            assert_eq!(missing_cask("Brave"), None, "installed");
            assert_eq!(missing_cask("Safari"), None, "comes with macOS");
            assert_eq!(missing_cask("Orion"), None, "not one of orion's");
        });
    }

    #[test]
    fn only_http_links_open() {
        assert!(!open_url("file:///etc/passwd", None));
        assert!(!open_url("javascript:alert(1)", Some("claude")));
        assert!(take_opened().is_empty());
        assert!(open_url(URL, Some("claude-2")));
        assert_eq!(
            take_opened_as(),
            [(URL.to_string(), Some("claude-2".to_string()))]
        );
    }

    /// `orion open-link` from a session opens in that session's account's
    /// browser and profile; with no browser picked, no session, or a
    /// session orion can't find, it is plain `open <url>`.
    #[test]
    fn a_link_a_session_opens_follows_its_accounts_browser() {
        let mut cfg = crate::config::Config::default();
        cfg.set_link_browser("claude-work", Some(pick("Chrome", Some("Profile 1"))));
        let route = |agent: Option<&str>, url: &str| {
            let mut ran = None;
            let ok = open_link(
                url,
                agent,
                |id| match id {
                    "a-work" => Some("claude-work".into()),
                    "a-plain" => Some("claude".into()),
                    _ => None,
                },
                || cfg.clone(),
                |opening| {
                    ran = Some(opening.clone());
                    true
                },
            );
            assert!(ok);
            match ran.expect("open ran") {
                Opening::Open(args) => args,
                other => panic!("not open(1): {other:?}"),
            }
        };
        assert_eq!(
            route(Some("a-work"), URL),
            [
                "-na",
                "Google Chrome",
                "--args",
                "--profile-directory=Profile 1",
                URL
            ]
        );
        assert_eq!(route(Some("a-plain"), URL), [URL], "no browser picked");
        assert_eq!(route(Some("unknown"), URL), [URL], "no such session");
        assert_eq!(route(None, URL), [URL], "no ORION_AGENT_ID");
        assert_eq!(
            route(Some("a-work"), "file:///tmp/x.html"),
            ["file:///tmp/x.html"],
            "not a web link: as the CLI would have opened it"
        );

        // No session: neither the database nor the config is read.
        let ok = open_link(
            URL,
            None,
            |_| panic!("looked up"),
            || panic!("config read"),
            |_| false,
        );
        assert!(!ok, "a failed open says so");
    }

    /// Every open(1) orion runs goes through here: a `Command::new("open")`
    /// anywhere else would hand a link to the default browser behind the
    /// account's back. `app_bundle.rs` launches orion's own app, never a
    /// link, and waits on it with a cleared environment.
    #[test]
    fn nothing_else_runs_open() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let allowed = ["open_url.rs", "app_bundle.rs"];
        let needle = concat!("Command::new(", "\"open\")");
        let mut found = Vec::new();
        let mut dirs = vec![src];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && !allowed.iter().any(|a| path.ends_with(a))
                    && std::fs::read_to_string(&path).unwrap().contains(needle)
                {
                    found.push(path.display().to_string());
                }
            }
        }
        assert!(found.is_empty(), "open(1) outside open_url.rs: {found:?}");
    }
}
