//! Handing things to macOS's open(1): the one place orion runs it for a
//! link or an app.
//!
//! A link opens in the browser picked on its account's row in Settings
//! (`b`, `harnesses.<id>.browser`): a link from a session's pane, or from a row
//! that belongs to a session, passes that session's account; every other
//! link passes none and opens in the system's default browser. A link for
//! one of Safari's profiles goes over AppleScript instead
//! ([`crate::safari_profile`]), and through open(1) only when that fails.

use crate::safari_profile::Miss;
use crate::view_jobs::{Answer, Jobs};
use orion_core::harness::LinkBrowser;

/// One browser an account's links can open in, beside the default one.
struct Browser {
    /// What orion calls it and the config stores (`harnesses.<id>.browser.app`).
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
    /// Chromium's `--profile-directory`, by the profile's folder in the
    /// browser's data, which is in this one of Application Support's.
    Chromium(&'static str),
    /// Firefox's `-P`, by the profile's name; its data is in this folder.
    Firefox(&'static str),
    /// Over AppleScript ([`crate::safari_profile`]).
    Safari,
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
        profile: Some(Profile::Chromium("Google/Chrome")),
        cask: Some(("google-chrome", "https://www.google.com/chrome/")),
    },
    Browser {
        name: "Firefox",
        app: "Firefox",
        profile: Some(Profile::Firefox("Firefox")),
        cask: Some(("firefox", "https://www.mozilla.org/firefox/")),
    },
    Browser {
        name: "Brave",
        app: "Brave Browser",
        profile: Some(Profile::Chromium("BraveSoftware/Brave-Browser")),
        cask: Some(("brave-browser", "https://brave.com/download/")),
    },
    Browser {
        name: "Edge",
        app: "Microsoft Edge",
        profile: Some(Profile::Chromium("Microsoft Edge")),
        cask: Some(("microsoft-edge", "https://www.microsoft.com/edge/download")),
    },
    Browser {
        name: "Vivaldi",
        app: "Vivaldi",
        profile: Some(Profile::Chromium("Vivaldi")),
        cask: Some(("vivaldi", "https://vivaldi.com/download/")),
    },
    Browser {
        name: "Zen",
        app: "Zen",
        profile: Some(Profile::Firefox("zen")),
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

/// What the system's own browser is typed and listed as.
pub const DEFAULT: &str = "default";

/// The browsers an account's links can be picked to open in: the ones this
/// Mac has, each with its profiles after it once it has more than one.
/// `safari` is Safari's, which has to be asked for them
/// ([`crate::safari_profile::profiles`]).
pub fn picks(safari: &[String]) -> Vec<LinkBrowser> {
    let mut picks = Vec::new();
    for browser in BROWSERS.iter().filter(|b| is_installed(b)) {
        let profiles = match browser.profile {
            Some(Profile::Chromium(data)) => crate::browser_profiles::chromium(data),
            Some(Profile::Firefox(data)) => crate::browser_profiles::firefox(data),
            Some(Profile::Safari) => Some(safari.to_vec()),
            None => None,
        };
        let profiles = profiles.filter(|all| all.len() > 1).unwrap_or_default();
        picks.extend(
            std::iter::once(None)
                .chain(profiles.into_iter().map(Some))
                .map(|profile| LinkBrowser {
                    app: browser.name.into(),
                    profile,
                }),
        );
    }
    picks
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

/// Whether the browser an account stores as `name` is on this Mac:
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

/// A browser as a list names it: `Chrome`, `Chrome · Work`, or `default`.
pub fn name(browser: Option<&LinkBrowser>) -> String {
    match browser {
        None => DEFAULT.into(),
        Some(LinkBrowser { app, profile }) => match profile {
            Some(p) => format!("{app} · {p}"),
            None => app.clone(),
        },
    }
}

/// [`name`] for a stored choice, with what stands in its way: `· not
/// installed` after a browser this Mac doesn't have, and `· needs
/// Accessibility` after a Safari profile while orion may not open its
/// window.
pub fn label(browser: Option<&LinkBrowser>) -> String {
    let mut label = name(browser);
    if browser.is_some_and(|b| installed(&b.app) == Some(false)) {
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
    let safari_profile = browser.is_some_and(|b| {
        matches!(known(&b.app), Some(b) if matches!(b.profile, Some(Profile::Safari)))
            && b.profile.as_deref().is_some_and(|p| !p.trim().is_empty())
    });
    safari_profile && !crate::accessibility::granted()
}

/// A stored choice as it is typed: the browser, then the profile after a
/// space.
pub fn typed(browser: Option<&LinkBrowser>) -> String {
    match browser {
        None => String::new(),
        Some(LinkBrowser { app, profile }) => match profile {
            Some(p) => format!("{app} {p}"),
            None => app.clone(),
        },
    }
}

/// Read a typed choice: empty or `default` is the system's browser; a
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
/// ask for one (Opera, Arc, an app typed by name) is ignored, as is one
/// Chrome or its like doesn't have, which the flag would make.
pub fn opening(url: &str, browser: Option<&LinkBrowser>) -> Opening {
    let Some(choice) = browser else {
        return Opening::Open(vec![url.into()]);
    };
    let found = known(&choice.app);
    let app = found.map_or(choice.app.as_str(), |b| b.app);
    let name = choice.profile.as_deref().map_or("", str::trim);
    let flags = match found.and_then(|b| b.profile).filter(|_| !name.is_empty()) {
        Some(Profile::Safari) => {
            return Opening::SafariProfile {
                profile: name.into(),
                url: url.into(),
            }
        }
        Some(Profile::Chromium(data)) => crate::browser_profiles::chromium_dir(data, name)
            .map(|dir| vec![format!("--profile-directory={dir}")]),
        Some(Profile::Firefox(_)) => Some(vec!["-P".into(), name.into()]),
        None => None,
    };
    let Some(flags) = flags else {
        return Opening::Open(in_app(app, url));
    };
    let mut args = vec!["-na".into(), app.into(), "--args".into()];
    args.extend(flags);
    args.push(url.into());
    Opening::Open(args)
}

/// Open `url` in the browser picked for account `account`'s links — the
/// default browser with no account, or none picked. The scheme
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

/// How `url` opens in the browser picked for account `account`'s links:
/// [`opening`] over the config `load` reads, which it reads only for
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
/// browser. No session, one orion can't find, no browser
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

    /// The pick list is this Mac's browsers, one with several profiles
    /// followed by them; a Chrome profile picked by the name Chrome shows
    /// opens by its folder, and one Chrome doesn't have in plain Chrome.
    #[test]
    fn the_picks_are_this_macs_browsers_and_their_profiles() {
        let home = tempfile::tempdir().unwrap();
        let places = crate::paths_util::Places::in_home(home.path());
        crate::paths_util::with_places(places, || {
            let names = |safari: &[&str]| -> Vec<String> {
                let safari: Vec<String> = safari.iter().map(|p| p.to_string()).collect();
                picks(&safari).iter().map(|b| name(Some(b))).collect()
            };
            assert_eq!(names(&[]), ["Safari"]);
            assert_eq!(names(&["Home"]), ["Safari"], "one profile is no choice");
            with_installed(&["Chrome", "Arc"], || {
                let chrome =
                    |profiles| crate::browser_profiles::write_chrome(home.path(), profiles);
                chrome(&[("Default", "Home"), ("Profile 1", "Work")]);
                assert_eq!(
                    names(&["Home", "Work"]),
                    [
                        "Safari",
                        "Safari · Home",
                        "Safari · Work",
                        "Chrome",
                        "Chrome · Home",
                        "Chrome · Work",
                        "Arc"
                    ]
                );
                let opens = |profile| opening(URL, Some(&pick("Chrome", Some(profile))));
                assert!(matches!(opens("Work"), Opening::Open(args)
                        if args.contains(&"--profile-directory=Profile 1".to_string())));
                assert_eq!(opens("Gone"), Opening::Open(in_app("Google Chrome", URL)));
            });
        });
    }

    /// A browser this Mac doesn't have says so, and `i` installs it by its
    /// cask.
    #[test]
    fn a_missing_browser_says_so() {
        with_installed(&["Firefox", "Brave"], || {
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
