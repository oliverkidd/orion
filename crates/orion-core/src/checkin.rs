//! CHECK-IN AGENT settings: `checkin` in config.json. One Claude session
//! you talk to from the Orion Slack DM, which sees and steers every other
//! session through the `orion` verbs. The TUI's Connections tab edits the
//! settings; the daemon's phone bridge reads them (`orion-daemon/src/checkin.rs`).

use serde::{Deserialize, Serialize};

/// `checkin` in the config file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct CheckInSettings {
    /// Plain DMs to the Orion bot go to the check-in agent. Off: a plain
    /// DM re-sends what waits on you, as before.
    pub enabled: bool,
    /// The project it runs in, by name or folder name (or the start of
    /// either); None (or no match) is the first project.
    pub project: Option<String>,
    /// The Claude account it starts on, by registry id; None is the
    /// default account. It moves itself to another one when this one is
    /// at its limit.
    pub account: Option<String>,
    /// Which plain DMs it answers.
    pub trigger: Trigger,
    /// Words added to its instructions.
    pub extra: String,
}

impl Default for CheckInSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            project: None,
            account: None,
            trigger: Trigger::EveryDm,
            extra: String::new(),
        }
    }
}

/// Which plain DMs reach the check-in agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// Every plain DM with words in it.
    EveryDm,
    /// Only one starting `@orion` or `orion,` (the prefix is taken off).
    Prefix,
}

impl Trigger {
    pub const ALL: [Trigger; 2] = [Trigger::EveryDm, Trigger::Prefix];

    /// As the Connections tab shows it.
    pub fn label(self) -> &'static str {
        match self {
            Trigger::EveryDm => "every DM",
            Trigger::Prefix => "DMs starting @orion",
        }
    }
}

/// The words of DM `text` the check-in agent is to get under `trigger`:
/// all of it for every DM, else what follows an `@orion` / `orion,` /
/// `orion:` prefix. None when the DM is not for it.
pub fn addressed(text: &str, trigger: Trigger) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let stripped = strip_prefix(text);
    match (trigger, stripped) {
        (_, Some(rest)) if !rest.is_empty() => Some(rest.to_string()),
        (_, Some(_)) => None,
        (Trigger::EveryDm, None) => Some(text.to_string()),
        (Trigger::Prefix, None) => None,
    }
}

fn strip_prefix(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    for prefix in ["@orion", "orion,", "orion:"] {
        if lower.starts_with(prefix) {
            let rest = &text[prefix.len()..];
            let rest = rest.trim_start_matches([',', ':']).trim();
            return Some(rest);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_dm_takes_the_words_and_a_prefix_is_taken_off() {
        assert_eq!(
            addressed("what's running?", Trigger::EveryDm).as_deref(),
            Some("what's running?")
        );
        assert_eq!(
            addressed("@orion what's running?", Trigger::EveryDm).as_deref(),
            Some("what's running?")
        );
        assert_eq!(addressed("   ", Trigger::EveryDm), None);
    }

    #[test]
    fn prefix_mode_answers_only_a_prefixed_dm() {
        assert_eq!(addressed("hello", Trigger::Prefix), None);
        assert_eq!(
            addressed("Orion, status please", Trigger::Prefix).as_deref(),
            Some("status please")
        );
        assert_eq!(
            addressed("orion: status", Trigger::Prefix).as_deref(),
            Some("status")
        );
        assert_eq!(addressed("@orion", Trigger::Prefix), None);
    }

    #[test]
    fn settings_default_off_and_read_partially() {
        let read: CheckInSettings = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert!(read.enabled);
        assert_eq!(read.trigger, Trigger::EveryDm);
        assert!(!CheckInSettings::default().enabled);
        let prefix: CheckInSettings = serde_json::from_str(r#"{"trigger": "prefix"}"#).unwrap();
        assert_eq!(prefix.trigger, Trigger::Prefix);
    }
}
