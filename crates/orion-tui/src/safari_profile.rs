//! Opening a link in one of Safari's profiles. Every other browser with
//! profiles takes one on its command line; Safari is asked over AppleScript
//! instead (`safari_profile.applescript`, which says how).
//!
//! Two of macOS's permissions come into it, both held by the app orion runs
//! in, Orion or a terminal. AUTOMATION, to talk to Safari at all, is asked for by macOS the
//! first time. ACCESSIBILITY is needed only when the profile has no window
//! open and one has to be made, through System Events, which macOS asks
//! AUTOMATION for as well. Whatever goes wrong, the caller opens the
//! link in Safari the plain way and says why ([`Miss::flash`]).

use std::process::{Command, Stdio};

const SCRIPT: &str = include_str!("safari_profile.applescript");
const LIST_SCRIPT: &str = include_str!("safari_profiles.applescript");

/// What Safari says of its profiles, for the list a browser is picked from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listed {
    /// Their names: all of them, or, without ACCESSIBILITY, the ones with a
    /// window open. Empty when Safari has one profile, or wouldn't say.
    Names(Vec<String>),
    /// Safari isn't open to be asked.
    Closed,
}

/// Ask Safari for its profiles and wait: a second or so, or for as long as
/// macOS's AUTOMATION prompt is up.
pub fn profiles() -> Listed {
    if crate::accessibility::granted() {
        match list("menu", from_menu) {
            Listed::Names(names) if names.is_empty() => {}
            listed => return listed,
        }
    }
    list("titles", |line| Some(line.to_string()))
}

/// Run the listing script `how`, each line of its answer read by `name`.
fn list(how: &str, name: fn(&str) -> Option<String>) -> Listed {
    let out = Command::new("osascript")
        .args(["-e", LIST_SCRIPT, "--", how])
        .stdin(Stdio::null())
        .output();
    match out {
        Ok(out) if out.status.success() => read_list(&String::from_utf8_lossy(&out.stdout), name),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            tracing::warn!(how, stderr = stderr.trim(), "Safari's profiles not listed");
            Listed::Names(Vec::new())
        }
        Err(err) => {
            tracing::warn!(%err, "osascript did not run");
            Listed::Names(Vec::new())
        }
    }
}

fn read_list(stdout: &str, name: fn(&str) -> Option<String>) -> Listed {
    if stdout.trim() == "closed" {
        return Listed::Closed;
    }
    let mut names: Vec<String> = Vec::new();
    for found in stdout.lines().map(str::trim).filter_map(name) {
        if !found.is_empty() && !names.contains(&found) {
            names.push(found);
        }
    }
    Listed::Names(names)
}

/// The profile a `New Work Window` menu item is for. None in another
/// language, where the windows' titles have to do.
fn from_menu(label: &str) -> Option<String> {
    Some(label.strip_prefix("New ")?.strip_suffix(" Window")?.into())
}

/// Why a link did not open in the profile it was meant for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Miss {
    /// Safari has no profile by that name.
    NoProfile,
    /// No window is open in it, and orion may not open one.
    NoAccessibility,
    /// The AUTOMATION prompt was answered no.
    NoAutomation,
    /// Anything else: logged, and not explained.
    Failed,
}

impl Miss {
    /// Read off `osascript`'s last words, which end in the error's number.
    fn read(stderr: &str) -> Self {
        let ends = |number: &str| stderr.trim_end().ends_with(number);
        if ends("(9001)") {
            Self::NoProfile
        } else if ends("(9002)") {
            Self::NoAccessibility
        } else if ends("(-1743)") {
            Self::NoAutomation
        } else {
            Self::Failed
        }
    }

    /// The footer's line, once the link has opened in Safari regardless.
    pub fn flash(self, profile: &str) -> String {
        match self {
            Self::NoProfile => format!("opened in Safari, which has no profile called {profile}"),
            Self::NoAccessibility => format!(
                "opened in Safari's last-used profile: to open a {profile} window, {}",
                crate::accessibility::WHERE
            ),
            Self::NoAutomation => format!(
                "opened in Safari's last-used profile: for {profile}, let Orion (or your \
                 terminal) control Safari and System Events in System Settings › Privacy & \
                 Security › Automation"
            ),
            Self::Failed => format!("opened in Safari, but couldn't reach its {profile} profile"),
        }
    }
}

/// `osascript`'s arguments. The profile and the link are the script's
/// arguments, never part of its text, and `--` keeps a profile that starts
/// with a dash from reading as an option.
fn args<'a>(profile: &'a str, url: &'a str) -> [&'a str; 5] {
    ["-e", SCRIPT, "--", profile, url]
}

/// Open `url` in Safari's `profile` and wait for it: a second or so, several
/// when Safari or a window has to be opened first, and up to a minute while
/// macOS's permission prompt is up.
pub fn open(profile: &str, url: &str) -> Result<(), Miss> {
    let out = Command::new("osascript")
        .args(args(profile, url))
        .stdin(Stdio::null())
        .output();
    match out {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            tracing::warn!(stderr = stderr.trim(), "Safari profile not opened");
            Err(Miss::read(&stderr))
        }
        Err(err) => {
            tracing::warn!(%err, "osascript did not run");
            Err(Miss::Failed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_miss_is_read_off_the_errors_number() {
        let cases = [
            (
                "1:2: execution error: no such profile (9001)\n",
                Miss::NoProfile,
            ),
            (
                "1:2: execution error: no Accessibility permission (9002)\n",
                Miss::NoAccessibility,
            ),
            (
                "1:2: execution error: Not authorised to send Apple events to Safari. (-1743)\n",
                Miss::NoAutomation,
            ),
            ("1:2: execution error: timed out. (-1712)\n", Miss::Failed),
            ("", Miss::Failed),
        ];
        for (stderr, want) in cases {
            assert_eq!(Miss::read(stderr), want, "{stderr:?}");
        }
        assert!(Miss::NoAccessibility
            .flash("Home (Test)")
            .contains("Home (Test)"));
    }

    /// A profile or a link is only ever an argument, so neither can be read
    /// as AppleScript or as an option.
    #[test]
    fn the_profile_and_link_stay_out_of_the_script() {
        let odd = r#"-e" & quit"#;
        assert_eq!(
            args(odd, "https://x.y"),
            ["-e", SCRIPT, "--", odd, "https://x.y"]
        );
    }

    /// The menu's labels and the windows' titles come to the same names,
    /// each once, and a closed Safari says so.
    #[test]
    fn the_profiles_are_read_off_the_menu_or_the_titles() {
        let names = |names: &[&str]| Listed::Names(names.iter().map(|n| n.to_string()).collect());
        assert_eq!(
            read_list(
                "New Home (Test) Window\nNew Work Window\nmissing value\n",
                from_menu
            ),
            names(&["Home (Test)", "Work"])
        );
        let titles = |line: &str| Some(line.to_string());
        assert_eq!(
            read_list("Work\nHome\nWork\n", titles),
            names(&["Work", "Home"])
        );
        assert_eq!(read_list("\n", titles), names(&[]));
        assert_eq!(read_list("closed\n", titles), Listed::Closed);
    }

    /// The scripts compile, which `osacompile` checks without running them.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_scripts_compile() {
        let dir = tempfile::tempdir().unwrap();
        for script in [SCRIPT, LIST_SCRIPT] {
            let out = Command::new("osacompile")
                .arg("-o")
                .arg(dir.path().join("x.scpt"))
                .args(["-e", script])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
