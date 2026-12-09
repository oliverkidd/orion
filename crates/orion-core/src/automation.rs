//! The AUTOMATIONS' ids and names: the tag a session an automation
//! started carries (`Agent::automation`) and what it is called wherever a
//! session's kind is shown — the TUI's grid and Needs you, the DAEMON's
//! phone messages. The one table both read; the TUI's
//! `automations::Automation` is the registry built on it.

/// `(id, name)` for every automation, in the order the Automations screen
/// lists them.
pub const ALL: [(&str, &str); 6] = [
    ("pr_fixer", "PR fixer"),
    ("bug_fixer", "Bug fixer"),
    ("feature_builder", "Feature builder"),
    ("week_review", "Week in review"),
    ("meeting_takeaways", "Meeting takeaways"),
    ("blue_sky", "Blue sky builder"),
];

/// The CHECK-IN AGENT's tag: the one session you talk to from the Orion
/// Slack DM (`orion-daemon/src/checkin.rs`). Not an automation the
/// Automations screen lists — orion starts it when a DM comes in — so it
/// is kept out of [`ALL`], but it is named like one wherever a session's
/// kind is shown.
pub const CHECKIN: (&str, &str) = ("checkin", "Check-in");

/// The name of the automation tagged `id`, if one is.
pub fn name(id: &str) -> Option<&'static str> {
    ALL.iter()
        .chain(std::iter::once(&CHECKIN))
        .find(|(known, _)| *known == id.trim())
        .map(|(_, name)| *name)
}

/// Whether the session tagged `id` is the CHECK-IN AGENT.
pub fn is_checkin(id: Option<&str>) -> bool {
    id.is_some_and(|id| id.trim() == CHECKIN.0)
}

/// The automations that build Linear tickets — the software factory's
/// intake. A session one of them started can be taken off the factory
/// (**Not for orion**).
pub const TICKET_RUNNERS: [&str; 2] = ["bug_fixer", "feature_builder"];

/// Whether the automation tagged `id` builds Linear tickets.
pub fn builds_tickets(id: &str) -> bool {
    TICKET_RUNNERS.contains(&id.trim())
}

/// What a session is called by kind: its automation's name, else `agent`.
pub fn kind_label(tag: Option<&str>) -> &'static str {
    tag.and_then(name).unwrap_or("agent")
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_tag_reads_as_its_name_and_none_as_agent() {
        assert_eq!(super::kind_label(Some("pr_fixer")), "PR fixer");
        assert_eq!(super::kind_label(Some("nope")), "agent");
        assert_eq!(super::kind_label(None), "agent");
    }

    #[test]
    fn the_check_in_agent_is_named_but_not_listed() {
        assert_eq!(super::kind_label(Some("checkin")), "Check-in");
        assert!(super::is_checkin(Some("checkin")));
        assert!(!super::is_checkin(Some("pr_fixer")) && !super::is_checkin(None));
        assert!(!super::ALL.iter().any(|(id, _)| *id == "checkin"));
    }

    #[test]
    fn only_the_bug_fixer_and_feature_builder_build_tickets() {
        assert!(super::builds_tickets("bug_fixer"));
        assert!(super::builds_tickets("feature_builder"));
        assert!(!super::builds_tickets("pr_fixer"));
        assert!(!super::builds_tickets("blue_sky"));
    }
}
