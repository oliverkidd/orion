//! macOS's ACCESSIBILITY permission, held by the app orion runs in: Orion,
//! or the terminal it was started from. orion needs it for one thing,
//! opening a window in one of Safari's profiles when none is open
//! ([`crate::safari_profile`]), so it is asked for where that comes up:
//! setup's Permissions page, a Safari profile picked for an account's links,
//! and a link that couldn't have its window.
//!
//! [`ask`] puts up macOS's own dialog, which lists the app under System
//! Settings → Privacy & Security → Accessibility for the user to turn on.
//! macOS grants it to the app's signature: Orion.app rebuilt on a newer
//! Ghostty (`app_bundle`) has to be turned on again.

use std::time::Duration;

/// What to turn on, and where, in a sentence's tail.
pub const WHERE: &str = "turn on Orion (or your terminal) in System Settings › Privacy & Security \
                         › Accessibility, off and on again if it already is";

/// How long a link that needs the permission leaves the user alone after
/// the last dialog: a no is an answer, not something to argue with on every
/// link.
const ASK_AGAIN: Duration = Duration::from_secs(24 * 60 * 60);

/// Kept in the data dir, its mtime when the dialog was last up. A file, since
/// `orion open-link` is a process a link.
const ASKED_FILE: &str = "accessibility-asked";

/// Whether the permission is there. Always, off a Mac, where nothing asks.
pub fn granted() -> bool {
    platform::granted()
}

/// Put up macOS's dialog, unless the permission is there already — or this
/// orion is on another Mac over ssh, where nobody would see it. Whether it
/// is up.
pub fn ask() -> bool {
    let up = !granted() && platform::ask();
    if up && !cfg!(test) {
        if let Err(err) = std::fs::write(asked_file(), "") {
            tracing::warn!(%err, "couldn't note the Accessibility ask");
        }
    }
    up
}

fn asked_file() -> std::path::PathBuf {
    orion_core::paths::data_dir().join(ASKED_FILE)
}

/// [`ask`] for a link, unless the dialog was up within [`ASK_AGAIN`].
pub fn ask_for_a_link() {
    if !asked_lately(&asked_file()) {
        ask();
    }
}

fn asked_lately(asked: &std::path::Path) -> bool {
    std::fs::metadata(asked)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|since| since < ASK_AGAIN)
}

#[cfg(all(target_os = "macos", not(test)))]
mod platform {
    use std::ffi::c_void;

    type CFTypeRef = *const c_void;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        static kAXTrustedCheckOptionPrompt: CFTypeRef;
        fn AXIsProcessTrusted() -> u8;
        fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> u8;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFBooleanTrue: CFTypeRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFDictionaryCreate(
            allocator: CFTypeRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            count: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
    }

    pub fn granted() -> bool {
        // SAFETY: takes nothing and only reads this process's standing.
        unsafe { AXIsProcessTrusted() != 0 }
    }

    pub fn ask() -> bool {
        if orion_core::host::is_remote_session() {
            return false;
        }
        // SAFETY: one key and one value, both constants the frameworks own;
        // the dictionary is this function's to release.
        unsafe {
            let options = CFDictionaryCreate(
                std::ptr::null(),
                &kAXTrustedCheckOptionPrompt,
                &kCFBooleanTrue,
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            if options.is_null() {
                return false;
            }
            AXIsProcessTrustedWithOptions(options);
            CFRelease(options);
            true
        }
    }
}

#[cfg(all(not(target_os = "macos"), not(test)))]
mod platform {
    pub fn granted() -> bool {
        true
    }

    pub fn ask() -> bool {
        false
    }
}

/// Under test the permission is what the test says, and asking counts.
#[cfg(test)]
mod platform {
    use std::cell::Cell;

    thread_local! {
        pub static GRANTED: Cell<bool> = const { Cell::new(true) };
        pub static ASKED: Cell<usize> = const { Cell::new(0) };
    }

    pub fn granted() -> bool {
        GRANTED.get()
    }

    pub fn ask() -> bool {
        ASKED.set(ASKED.get() + 1);
        true
    }
}

/// Run `f` without the permission, and count the dialogs it put up.
#[cfg(test)]
pub(crate) fn without<T>(f: impl FnOnce() -> T) -> (T, usize) {
    platform::GRANTED.set(false);
    platform::ASKED.set(0);
    let out = f();
    platform::GRANTED.set(true);
    (out, platform::ASKED.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_asks_only_without_the_permission() {
        ask();
        assert_eq!(without(|| ()).1, 0);
        assert_eq!(without(ask).1, 1);
    }

    #[test]
    fn a_link_that_asked_leaves_the_next_ones_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(ASKED_FILE);
        assert!(!asked_lately(&file), "never asked");
        std::fs::write(&file, "").unwrap();
        assert!(asked_lately(&file));
        let before = std::time::SystemTime::now() - ASK_AGAIN - Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(before)
            .unwrap();
        assert!(!asked_lately(&file), "a day on");
    }
}
