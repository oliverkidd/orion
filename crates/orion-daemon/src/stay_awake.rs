//! STAY AWAKE: keeping this Mac from sleeping while you are away, so its
//! sessions carry on and `orion ssh` from another laptop still reaches it.
//! Two holds, for the two ways of leaving:
//!
//! - **By hand** (⌘⇧A): `pmset disablesleep 1`, the one setting that keeps
//!   a Mac awake with its lid shut, on battery too. It is system-wide and
//!   outlasts every process, so a MARKER in the data dir says it is
//!   orion's to undo: a daemon that starts and finds one takes the hold
//!   over. Sleep already off when you left is someone else's, and is left
//!   as it was. pmset needs root, which a rule in `/etc/sudoers.d` grants
//!   for these two commands alone (`orion_core::away::SLEEP_RULE`; the TUI
//!   installs it, asking for your password, on the first ⌘⇧A).
//! - **Idle** (no keys or mouse for `away.idle_minutes`): a power
//!   assertion, which needs no permission and goes with the daemon. The
//!   Mac doesn't doze off on its own, but shutting the lid still puts it
//!   to sleep: only ⌘⇧A holds through that.
//!
//! The hold by hand ends when you are back at this Mac: a key in an orion
//! on it, or its screen unlocked after it was locked. A key in an orion
//! over ssh is not that ([`Daemon::set_away_by_hand`]'s `keep_awake`) —
//! letting go there would put a shut Mac to sleep under the very
//! connection the key came in on.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use orion_core::away::{Awake, AwaySettings, Signals, PMSET, SUDO};

use crate::registry::Daemon;

/// The MARKER's name in the data dir.
const MARKER: &str = "stay-awake";

/// What this needs of the system, so the tests can stand in for it.
trait Sleep {
    /// Whether sleep is disabled now; None when it can't be read.
    fn disabled(&self) -> Option<bool>;
    /// `pmset disablesleep`, without ever asking for a password.
    fn disable(&self, on: bool) -> bool;
}

struct Pmset;

impl Sleep for Pmset {
    fn disabled(&self) -> Option<bool> {
        let out = Command::new(PMSET)
            .arg("-g")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        parse_disabled(&String::from_utf8_lossy(&out.stdout))
    }

    fn disable(&self, on: bool) -> bool {
        Command::new(SUDO)
            .args(["-n", PMSET, "disablesleep", if on { "1" } else { "0" }])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

/// `SleepDisabled` out of `pmset -g`.
fn parse_disabled(text: &str) -> Option<bool> {
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some("SleepDisabled")).then(|| words.next() == Some("1"))
    })
}

/// Bring the system to `want`, `marker` saying whether the hold is ours.
/// The marker is written before sleep goes off and removed only once it is
/// back, so whatever stops orion in between, the next daemon undoes it.
fn apply(want: bool, sleep: &impl Sleep, marker: &Path) -> Awake {
    let ours = marker.exists();
    if !want {
        if !ours {
            return Awake::Off;
        }
        if !sleep.disable(false) {
            return Awake::Stuck;
        }
        if let Err(err) = std::fs::remove_file(marker) {
            tracing::warn!(?err, "the stay-awake marker was not removed");
        }
        return Awake::Off;
    }
    // Off already, by an orion or by someone else: nothing to do either way.
    if sleep.disabled() == Some(true) {
        return Awake::On;
    }
    if let Err(err) = std::fs::write(marker, "") {
        tracing::warn!(?err, "the stay-awake marker was not written");
        return Awake::Refused;
    }
    if sleep.disable(true) && sleep.disabled() != Some(false) {
        return Awake::On;
    }
    let _ = std::fs::remove_file(marker);
    Awake::Refused
}

#[derive(Default)]
struct Hold {
    /// Held by hand.
    by_hand: bool,
    /// The screen has been seen locked since: unlocking it ends the hold.
    locked: bool,
}

impl Hold {
    /// Take the lock reading in; true when it ends the hold.
    fn unlocked(&mut self, locked: Option<bool>) -> bool {
        match (self.by_hand, locked) {
            (true, Some(true)) => self.locked = true,
            (true, Some(false)) if self.locked => {
                *self = Hold::default();
                return true;
            }
            _ => {}
        }
        false
    }
}

/// Whether the idle hold applies: idle past the threshold, with the lid
/// open. A shut Mac woken for a moment in the background reads as idle for
/// hours, and must go back to sleep.
fn idle_hold(settings: &AwaySettings, signals: Signals, lid_shut: bool) -> bool {
    settings.is_idle(signals) && !lid_shut
}

/// How often a release that failed is tried again.
const RETRY_EVERY: Duration = Duration::from_secs(60);

/// The daemon's STAY AWAKE state.
#[derive(Default)]
pub struct StayAwake {
    hold: Mutex<Hold>,
    /// One `pmset` at a time, the last want winning.
    applying: tokio::sync::Mutex<()>,
    /// When a release that failed is next tried again.
    retry_at: Mutex<Option<Instant>>,
    #[cfg(target_os = "macos")]
    idle: Mutex<Option<crate::macos::AwakeAssertion>>,
}

impl StayAwake {
    fn wanted(&self) -> bool {
        self.hold.lock().unwrap().by_hand
    }

    /// Whether a failed release is due another try at `now`; the one after
    /// is [`RETRY_EVERY`] later. Why it failed, a rule gone from sudoers,
    /// isn't put right between two looks at the signals.
    fn retry_due(&self, now: Instant) -> bool {
        let mut at = self.retry_at.lock().unwrap();
        let due = at.is_none_or(|at| now >= at);
        if due {
            *at = Some(now + RETRY_EVERY);
        }
        due
    }
}

fn marker() -> PathBuf {
    orion_core::paths::data_dir().join(MARKER)
}

/// Whether the holds are applied here: never under a unit test.
pub(crate) fn enabled() -> bool {
    !cfg!(test) && orion_core::env::stay_awake_allowed()
}

impl Daemon {
    /// Hold this Mac awake by hand, or let it go.
    pub(crate) fn hold_awake(self: &Arc<Self>, on: bool) {
        if !enabled() {
            return;
        }
        *self.stay_awake.hold.lock().unwrap() = Hold {
            by_hand: on,
            locked: false,
        };
        self.apply_awake();
    }

    fn apply_awake(self: &Arc<Self>) {
        let daemon = self.clone();
        tokio::spawn(async move {
            let _one = daemon.stay_awake.applying.lock().await;
            let want = daemon.stay_awake.wanted();
            let Ok(awake) =
                tokio::task::spawn_blocking(move || apply(want, &Pmset, &marker())).await
            else {
                return;
            };
            tracing::info!(want, ?awake, "stay awake");
            daemon.note_awake(awake);
        });
    }

    /// Take over a hold an earlier daemon left. You may have come back
    /// while none ran, so the screen counts as having been locked: found
    /// unlocked, the hold ends at once.
    pub(crate) fn resume_awake(self: &Arc<Self>) {
        if !enabled() || !marker().exists() {
            return;
        }
        *self.stay_awake.hold.lock().unwrap() = Hold {
            by_hand: true,
            locked: true,
        };
        self.apply_awake();
    }

    /// The Mac's signals, just read: end the hold by hand when you have
    /// unlocked the screen, retry a release that failed, and take or drop
    /// the idle hold.
    pub(crate) fn awake_signals(self: &Arc<Self>, settings: &AwaySettings, signals: Signals) {
        if !enabled() {
            return;
        }
        if self
            .stay_awake
            .hold
            .lock()
            .unwrap()
            .unlocked(signals.locked)
        {
            self.set_away_by_hand(false, false);
        } else if self.away.awake() == Awake::Stuck && self.stay_awake.retry_due(Instant::now()) {
            self.apply_awake();
        }
        #[cfg(target_os = "macos")]
        {
            let hold = idle_hold(settings, signals, crate::macos::lid_shut() == Some(true));
            let mut idle = self.stay_awake.idle.lock().unwrap();
            if hold && idle.is_none() {
                *idle = crate::macos::AwakeAssertion::new();
            } else if !hold {
                *idle = None;
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = idle_hold(settings, signals, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    struct Fake {
        disabled: Cell<bool>,
        allowed: Cell<bool>,
        calls: RefCell<Vec<bool>>,
    }

    impl Fake {
        fn new(disabled: bool, allowed: bool) -> Self {
            Self {
                disabled: Cell::new(disabled),
                allowed: Cell::new(allowed),
                calls: RefCell::default(),
            }
        }
    }

    impl Sleep for Fake {
        fn disabled(&self) -> Option<bool> {
            Some(self.disabled.get())
        }
        fn disable(&self, on: bool) -> bool {
            self.calls.borrow_mut().push(on);
            if self.allowed.get() {
                self.disabled.set(on);
            }
            self.allowed.get()
        }
    }

    #[test]
    fn pmset_says_whether_sleep_is_disabled() {
        let text =
            "System-wide power settings:\n SleepDisabled\t\t1\nCurrently in use:\n sleep 1\n";
        assert_eq!(parse_disabled(text), Some(true));
        assert_eq!(parse_disabled(" SleepDisabled\t\t0\n"), Some(false));
        assert_eq!(parse_disabled(" sleep 1\n"), None);
    }

    #[test]
    fn a_hold_goes_on_and_comes_off() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(MARKER);
        let mac = Fake::new(false, true);
        assert_eq!(apply(true, &mac, &marker), Awake::On);
        assert!(mac.disabled.get() && marker.exists());
        assert_eq!(apply(false, &mac, &marker), Awake::Off);
        assert!(!mac.disabled.get() && !marker.exists());
    }

    /// Sleep someone else turned off is not orion's to turn back on.
    #[test]
    fn sleep_already_off_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(MARKER);
        let mac = Fake::new(true, true);
        assert_eq!(apply(true, &mac, &marker), Awake::On);
        assert_eq!(apply(false, &mac, &marker), Awake::Off);
        assert!(mac.disabled.get());
        assert!(mac.calls.borrow().is_empty());
    }

    #[test]
    fn without_permission_nothing_is_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(MARKER);
        let mac = Fake::new(false, false);
        assert_eq!(apply(true, &mac, &marker), Awake::Refused);
        assert!(!marker.exists());
        assert_eq!(apply(false, &mac, &marker), Awake::Off);
    }

    #[test]
    fn a_failed_release_is_tried_once_a_minute() {
        let state = StayAwake::default();
        let now = Instant::now();
        assert!(state.retry_due(now));
        assert!(!state.retry_due(now + Duration::from_secs(5)));
        assert!(state.retry_due(now + RETRY_EVERY));
    }

    /// A release that fails keeps the marker, so it is tried again — by
    /// the next look, or the next daemon.
    #[test]
    fn a_failed_release_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(MARKER);
        let mac = Fake::new(false, true);
        apply(true, &mac, &marker);
        mac.allowed.set(false);
        assert_eq!(apply(false, &mac, &marker), Awake::Stuck);
        assert!(marker.exists());
        mac.allowed.set(true);
        assert_eq!(apply(false, &mac, &marker), Awake::Off);
        assert!(!mac.disabled.get() && !marker.exists());
    }

    #[test]
    fn unlocking_the_screen_ends_the_hold_and_an_unlocked_one_does_not() {
        let mut hold = Hold {
            by_hand: true,
            locked: false,
        };
        assert!(!hold.unlocked(Some(false)), "never locked: still leaving");
        assert!(!hold.unlocked(Some(true)));
        assert!(!hold.unlocked(None), "unread is not unlocked");
        assert!(hold.unlocked(Some(false)), "back");
        assert!(!hold.by_hand);
        assert!(!hold.unlocked(Some(false)), "once");
    }

    /// The real assertion on this Mac shows in `pmset -g assertions` while
    /// it is held, and not after.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_idle_hold_is_a_real_assertion() {
        let held = || {
            let out = Command::new(PMSET)
                .args(["-g", "assertions"])
                .output()
                .unwrap();
            let pid = format!("pid {}(", std::process::id());
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|l| l.contains(&pid) && l.contains("PreventUserIdleSystemSleep"))
        };
        assert!(!held());
        let hold = crate::macos::AwakeAssertion::new().expect("an assertion");
        assert!(held());
        drop(hold);
        assert!(!held());
        assert!(Pmset.disabled().is_some(), "pmset -g says SleepDisabled");
    }

    #[test]
    fn idle_holds_only_with_the_lid_open() {
        let settings = AwaySettings::default();
        let idle = |mins: u64| Signals {
            locked: Some(false),
            idle: Some(Duration::from_secs(mins * 60)),
        };
        assert!(!idle_hold(&settings, idle(9), false));
        assert!(idle_hold(&settings, idle(10), false));
        assert!(!idle_hold(&settings, idle(10), true), "lid shut");
        let locked = Signals {
            locked: Some(true),
            idle: Some(Duration::ZERO),
        };
        assert!(!idle_hold(&settings, locked, false), "locked is not idle");
    }
}
