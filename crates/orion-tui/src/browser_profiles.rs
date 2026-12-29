//! The profiles of the browsers on this Mac, by the names the browsers
//! show for them, read from the files each browser keeps them in. Safari
//! keeps its own out of reach: [`crate::safari_profile::profiles`] asks it.

use std::path::{Path, PathBuf};

use crate::paths_util::Places;

/// One profile of a Chromium browser.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Chromium {
    /// Its folder in the browser's data dir, which `--profile-directory`
    /// takes: `Profile 1`.
    dir: String,
    /// The name its browser shows for it.
    name: String,
}

/// Every profile of the Chromium browser whose data is in `data`, as
/// orion names it: what the browser shows, or its folder where that would
/// not tell it from another. None when the browser has no record of any.
pub fn chromium(data: &str) -> Option<Vec<String>> {
    let all = read_chromium(&support(data)?)?;
    Some(all.iter().map(|p| known_as(p, &all)).collect())
}

/// The folder `--profile-directory` takes for the profile typed or picked
/// as `name`, its folder's name or the one the browser shows. None when
/// the browser has no such profile, which the flag would make a new one of;
/// `name` itself when orion can't read which it has.
pub fn chromium_dir(data: &str, name: &str) -> Option<String> {
    let Some(all) = support(data).and_then(|dir| read_chromium(&dir)) else {
        return Some(name.to_string());
    };
    all.iter()
        .find(|p| p.dir == name)
        .or_else(|| all.iter().find(|p| p.name.eq_ignore_ascii_case(name)))
        .map(|p| p.dir.clone())
}

fn known_as(profile: &Chromium, all: &[Chromium]) -> String {
    let taken = all.iter().any(|other| {
        other.dir != profile.dir
            && (other.name.eq_ignore_ascii_case(&profile.name) || other.dir == profile.name)
    });
    if taken || profile.name.is_empty() {
        profile.dir.clone()
    } else {
        profile.name.clone()
    }
}

/// Chromium's `Local State`: `profile.info_cache`, by folder.
fn read_chromium(data: &Path) -> Option<Vec<Chromium>> {
    let text = std::fs::read_to_string(data.join("Local State")).ok()?;
    let state: serde_json::Value = serde_json::from_str(&text).ok()?;
    let cache = state.get("profile")?.get("info_cache")?.as_object()?;
    Some(
        cache
            .iter()
            .map(|(dir, info)| Chromium {
                dir: dir.clone(),
                name: info["name"].as_str().unwrap_or_default().trim().to_string(),
            })
            .collect(),
    )
}

/// Every profile of the Firefox browser whose data is in `data`, by the
/// name `-P` takes: `profiles.ini`'s `[Profile…]` sections.
pub fn firefox(data: &str) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(support(data)?.join("profiles.ini")).ok()?;
    let mut in_profile = false;
    let mut names = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_profile = line.starts_with("[Profile");
        } else if let Some(name) = line.strip_prefix("Name=").filter(|_| in_profile) {
            names.push(name.to_string());
        }
    }
    Some(names)
}

/// `data` under this user's Application Support, where Mac apps keep theirs.
fn support(data: &str) -> Option<PathBuf> {
    let home = Places::of_this_machine().home?;
    Some(home.join("Library/Application Support").join(data))
}

/// Give the test machine's home `home` a Chrome with `profiles`, `(folder,
/// name)`.
#[cfg(test)]
pub(crate) fn write_chrome(home: &Path, profiles: &[(&str, &str)]) {
    let data = home.join("Library/Application Support/Google/Chrome");
    std::fs::create_dir_all(&data).unwrap();
    let cache: serde_json::Map<String, serde_json::Value> = profiles
        .iter()
        .map(|(dir, name)| (dir.to_string(), serde_json::json!({ "name": name })))
        .collect();
    let state = serde_json::json!({"profile": {"info_cache": cache}});
    std::fs::write(data.join("Local State"), state.to_string()).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths_util::with_places;

    const CHROME: &str = "Google/Chrome";

    /// A profile goes by the name its browser shows, unless another has it
    /// too, and either that or its folder finds the folder.
    #[test]
    fn chromes_profiles_go_by_the_names_it_shows() {
        let home = tempfile::tempdir().unwrap();
        with_places(Places::in_home(home.path()), || {
            assert_eq!(chromium(CHROME), None, "no Chrome here");
            assert_eq!(chromium_dir(CHROME, "Work"), Some("Work".into()), "unread");
            write_chrome(
                home.path(),
                &[
                    ("Default", "Home"),
                    ("Profile 1", "Work"),
                    ("Profile 2", "Test"),
                    ("Profile 3", "Test"),
                ],
            );
            assert_eq!(
                chromium(CHROME).unwrap(),
                ["Home", "Work", "Profile 2", "Profile 3"]
            );
            assert_eq!(chromium_dir(CHROME, "work"), Some("Profile 1".into()));
            assert_eq!(chromium_dir(CHROME, "Profile 3"), Some("Profile 3".into()));
            assert_eq!(chromium_dir(CHROME, "Nope"), None);
        });
    }

    #[test]
    fn firefoxs_profiles_are_the_ones_in_its_ini() {
        let home = tempfile::tempdir().unwrap();
        let data = home.path().join("Library/Application Support/Firefox");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            data.join("profiles.ini"),
            "[Install123]\nName=not-one\n\n[Profile1]\nName=work\nPath=Profiles/x\n\n\
             [Profile0]\nName=default-release\n\n[General]\nVersion=2\n",
        )
        .unwrap();
        with_places(Places::in_home(home.path()), || {
            assert_eq!(firefox("Firefox").unwrap(), ["work", "default-release"]);
            assert_eq!(firefox("zen"), None);
        });
    }
}
