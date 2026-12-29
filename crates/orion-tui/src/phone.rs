//! The TUI's side of the PHONE BRIDGE (the daemon's `phone`, `away` and
//! `slack`): AWAY BY HAND (⌘⇧A, cleared by the next key) and the
//! permission it needs to keep the Mac awake, how the Slack
//! connection stands for Settings › Connections, and `c` / `o` there —
//! the three tokens pasted into the Keychain, or forgotten.

use orion_core::away::{Awake, SLEEP_GRANT, SLEEP_RULE};
use orion_core::{ClientRequest, SlackStatus};

use crate::app::{App, Overlay, PromptKind};

use orion_core::secrets::{SLACK_ACCOUNTS, SLACK_SERVICE};

/// The three tokens, in the order `c` asks for them (`SLACK_ACCOUNTS`'s):
/// what each starts with, and where to find it.
pub const TOKENS: [(&str, &str); 3] = [
    (
        "xapp-",
        "App-level token (xapp-…): Basic Information › App-Level Tokens, with connections:write",
    ),
    (
        "xoxb-",
        "Bot token (xoxb-…): OAuth & Permissions › Bot User OAuth Token",
    ),
    (
        "xoxp-",
        "User token (xoxp-…): OAuth & Permissions › User OAuth Token",
    ),
];

/// ⌘⇧A: away by hand, or back. Away also keeps this Mac awake, lid shut
/// included; the first time, that needs your password, asked for in a
/// terminal modal before away goes on.
pub fn toggle_away(app: &mut App) {
    if app.away_by_hand {
        back(app);
        app.flash = Some(crate::flash::Flash::note("Back at the desk"));
        return;
    }
    if needs_permission() && crate::claude_accounts::run(app, allow_sleep_control()) {
        app.away_after_editor = true;
        return;
    }
    go_away(app);
}

/// The terminal modal closed: away now, if ⌘⇧A was waiting on it. Refused
/// there, the daemon says the Mac will still sleep.
pub fn editor_closed(app: &mut App) {
    if std::mem::take(&mut app.away_after_editor) {
        go_away(app);
    }
}

fn go_away(app: &mut App) {
    app.away_by_hand = true;
    app.awake_asked = true;
    // Last time's refusal is no answer to this one.
    if app.awake == Awake::Refused {
        app.awake = Awake::Off;
    }
    app.outbox.push(ClientRequest::SetAway {
        on: true,
        keep_awake: true,
    });
    app.flash = Some(crate::flash::Flash::note(away_line(app)));
    app.dirty = true;
}

/// Back at the keys. Over ssh that is not back at this Mac, which stays
/// awake: let go, one with its lid shut would sleep and drop the
/// connection.
fn back(app: &mut App) {
    app.away_by_hand = false;
    app.awake_asked = false;
    if !app.is_remote {
        app.awake = Awake::Off;
    }
    app.outbox.push(ClientRequest::SetAway {
        on: false,
        keep_awake: app.is_remote,
    });
    app.dirty = true;
}

/// What the footer says of being away by hand, by what is known so far.
fn away_line(app: &App) -> String {
    let phone = match app.slack_status.workspace.is_some() {
        true => "a session that starts waiting goes to your phone",
        false => "connect Slack in Settings › Connections to reach your phone",
    };
    match app.awake {
        Awake::On => format!("Away: this Mac stays awake, safe to shut the lid · {phone}"),
        Awake::Refused => format!("Away, but this Mac still sleeps with its lid shut · {phone}"),
        Awake::Off | Awake::Stuck => format!("Away until your next key · {phone}"),
    }
}

/// Whether this Mac has yet to let orion turn its sleep off and on.
#[cfg(not(test))]
fn needs_permission() -> bool {
    orion_core::env::stay_awake_allowed() && !std::path::Path::new(SLEEP_RULE).exists()
}

#[cfg(test)]
thread_local! {
    static NEEDS_PERMISSION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn needs_permission() -> bool {
    NEEDS_PERMISSION.with(|n| n.get())
}

/// The password prompt that installs [`SLEEP_RULE`], checked by `visudo`
/// before it goes anywhere near sudo's own folder.
fn allow_sleep_control() -> crate::claude_accounts::AuthCommand {
    let script = format!(
        "echo 'Away keeps this Mac awake with its lid shut. macOS needs your password once,'\n\
         echo 'to let orion turn sleep off and on without asking again.'\n\
         echo\n\
         f=$(mktemp) || exit 1\n\
         trap 'rm -f \"$f\"' EXIT\n\
         printf '#%s {SLEEP_GRANT}\\n' \"$(/usr/bin/id -u)\" > \"$f\"\n\
         /usr/sbin/visudo -cqf \"$f\" || exit 1\n\
         {sudo} /usr/bin/install -o root -g wheel -m 0440 \"$f\" {SLEEP_RULE}",
        sudo = orion_core::away::SUDO,
    );
    crate::claude_accounts::AuthCommand::script("Away · keep this Mac awake", script)
}

/// A key pressed anywhere: the first one after AWAY BY HAND went on says
/// you are back — unless it is the toggle itself, which does its own. On
/// the Mac itself so does one after an orion over ssh took the flag off
/// and left the Mac awake.
pub fn note_key(app: &mut App, key: &crossterm::event::KeyEvent) {
    let held = app.awake == Awake::On && !app.is_remote;
    if !app.away_by_hand && !held {
        return;
    }
    let chord = crate::keymap::KeyChord::from_event(key);
    if app
        .keymap
        .chords(crate::keymap::Action::AwayToggle)
        .contains(&chord)
    {
        return;
    }
    back(app);
}

/// `ServerEvent::AwayChanged`.
pub fn away_changed(app: &mut App, away: bool, by_hand: bool, awake: Awake) {
    app.away = away;
    app.away_by_hand = by_hand;
    app.awake = awake;
    if awake == Awake::Stuck {
        app.flash = Some(crate::flash::Flash::failed(
            "This Mac won't sleep yet: turning sleep back on failed, trying again",
        ));
    } else if app.awake_asked && by_hand && awake != Awake::Off {
        app.awake_asked = false;
        app.flash = Some(crate::flash::Flash::note(away_line(app)));
    }
    app.dirty = true;
}

/// `ServerEvent::SlackStatus`.
pub fn slack_changed(app: &mut App, status: SlackStatus) {
    app.slack_status = status;
    app.dirty = true;
}

/// The SLACK status row's value: the workspace, what is wrong, or that
/// there is nothing to connect.
pub fn status_label(status: &SlackStatus) -> String {
    match status {
        SlackStatus {
            problem: Some(problem),
            ..
        } => problem.clone(),
        SlackStatus {
            workspace: Some(workspace),
            ..
        } => workspace.clone(),
        SlackStatus {
            configured: true, ..
        } => "connecting…".into(),
        _ => crate::config::NOT_CONNECTED.into(),
    }
}

/// `c` on the SLACK status row: the first of the three token prompts.
pub fn connect(app: &mut App) {
    crate::event_loop::open_prompt(
        app,
        PromptKind::SlackToken {
            step: 0,
            tokens: Vec::new(),
        },
    );
}

/// The token prompt's title, label and prefill for `step`.
pub fn prompt_text(step: usize) -> (String, String) {
    let (_, what) = TOKENS[step.min(TOKENS.len() - 1)];
    (
        format!("Connect Slack · {} of {}", step + 1, TOKENS.len()),
        format!("{what} (empty = cancel)"),
    )
}

/// Enter on token prompt `step`: the next prompt, or — the third in — all
/// three saved and the daemon told to connect. A token that doesn't start
/// as it should is asked for again.
pub fn submit_token(app: &mut App, step: usize, mut tokens: Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty() {
        crate::event_loop::reopen_settings(app);
        return;
    }
    let (prefix, _) = TOKENS[step];
    if !value.starts_with(prefix) {
        app.flash = Some(crate::flash::Flash::failed(format!(
            "that is not a {prefix}… token"
        )));
        crate::event_loop::open_prompt(app, PromptKind::SlackToken { step, tokens });
        return;
    }
    tokens.push(value.to_string());
    if step + 1 < TOKENS.len() {
        crate::event_loop::open_prompt(
            app,
            PromptKind::SlackToken {
                step: step + 1,
                tokens,
            },
        );
        return;
    }
    let saved = SLACK_ACCOUNTS
        .iter()
        .zip(&tokens)
        .try_for_each(|(account, token)| orion_core::secrets::set(SLACK_SERVICE, account, token));
    crate::event_loop::reopen_settings(app);
    match saved {
        Ok(()) => {
            app.outbox.push(ClientRequest::SlackReconnect);
            settings_note(app, "Slack: connecting…");
        }
        Err(why) => settings_note(app, format!("the tokens were not saved: {why}")),
    }
}

/// `o` on the SLACK status row: the tokens forgotten, the bridge down.
pub fn disconnect(app: &mut App) {
    for account in SLACK_ACCOUNTS {
        orion_core::secrets::delete(SLACK_SERVICE, account);
    }
    app.outbox.push(ClientRequest::SlackReconnect);
    settings_note(
        app,
        "Slack disconnected; its tokens are gone from the Keychain",
    );
}

fn settings_note(app: &mut App, text: impl Into<String>) {
    if let Some(Overlay::Settings(view)) = &mut app.overlay {
        view.info(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_row_says_where_it_stands() {
        assert_eq!(
            status_label(&SlackStatus::default()),
            crate::config::NOT_CONNECTED
        );
        let connecting = SlackStatus {
            configured: true,
            ..SlackStatus::default()
        };
        assert_eq!(status_label(&connecting), "connecting…");
        let up = SlackStatus {
            workspace: Some("Acme".into()),
            ..connecting.clone()
        };
        assert_eq!(status_label(&up), "Acme");
        let down = SlackStatus {
            problem: Some("Slack: boom".into()),
            ..up
        };
        assert_eq!(status_label(&down), "Slack: boom");
    }

    fn sent(app: &mut App) -> Vec<(bool, bool)> {
        std::mem::take(&mut app.outbox)
            .into_iter()
            .filter_map(|r| match r {
                ClientRequest::SetAway { on, keep_awake } => Some((on, keep_awake)),
                _ => None,
            })
            .collect()
    }

    fn key(app: &mut App) {
        let key = crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('j'));
        note_key(app, &key);
    }

    fn app(is_remote: bool) -> App {
        let mut app = App::new();
        app.is_remote = is_remote;
        app
    }

    /// The lid is only called safe once the daemon says the Mac stays
    /// awake, and a key on the Mac lets it sleep again.
    #[test]
    fn away_says_the_lid_is_safe_once_it_is() {
        let mut app = app(false);
        toggle_away(&mut app);
        assert_eq!(sent(&mut app), [(true, true)]);
        assert!(!app.flash.as_ref().unwrap().contains("lid"));
        away_changed(&mut app, true, true, Awake::Off);
        assert!(!app.flash.as_ref().unwrap().contains("lid"));
        away_changed(&mut app, true, true, Awake::On);
        assert!(app.flash.as_ref().unwrap().contains("safe to shut the lid"));
        key(&mut app);
        assert_eq!(sent(&mut app), [(false, false)]);
        key(&mut app);
        assert!(sent(&mut app).is_empty(), "back once");
    }

    #[test]
    fn a_mac_that_would_not_stay_awake_says_so() {
        let mut app = app(false);
        toggle_away(&mut app);
        away_changed(&mut app, true, true, Awake::Refused);
        assert!(app.flash.as_ref().unwrap().contains("still sleeps"));
    }

    /// Over ssh neither a key nor ⌘⇧A lets the Mac sleep: its lid may be
    /// shut, and sleeping would drop the connection.
    #[test]
    fn over_ssh_the_mac_stays_awake() {
        let mut app = app(true);
        away_changed(&mut app, true, true, Awake::On);
        key(&mut app);
        assert_eq!(sent(&mut app), [(false, true)]);
        away_changed(&mut app, false, false, Awake::On);
        key(&mut app);
        assert!(sent(&mut app).is_empty(), "nothing left to say");
        away_changed(&mut app, true, true, Awake::On);
        toggle_away(&mut app);
        assert_eq!(sent(&mut app), [(false, true)]);
    }

    /// A refusal left from last time isn't said again before the daemon has
    /// answered this one.
    #[test]
    fn an_old_refusal_is_not_this_times_answer() {
        let mut app = app(true);
        away_changed(&mut app, false, false, Awake::Refused);
        toggle_away(&mut app);
        assert!(app
            .flash
            .take()
            .unwrap()
            .text
            .contains("until your next key"));
        away_changed(&mut app, true, true, Awake::Off);
        away_changed(&mut app, true, true, Awake::On);
        assert!(app.flash.take().unwrap().text.contains("safe to shut"));
    }

    /// The flag went over ssh; the first key back on the Mac still lets
    /// it sleep.
    #[test]
    fn a_key_on_the_mac_ends_what_ssh_left() {
        let mut app = app(false);
        away_changed(&mut app, false, false, Awake::On);
        key(&mut app);
        assert_eq!(sent(&mut app), [(false, false)]);
    }

    /// What the password installs, with sudo and its folder swapped for
    /// ones a test may write: a file `visudo` accepts, for this user.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_permission_script_writes_a_valid_rule() {
        let dir = tempfile::tempdir().unwrap();
        let rule = dir.path().join("rule");
        let command = allow_sleep_control();
        let sudo = format!(
            "{} /usr/bin/install -o root -g wheel",
            orion_core::away::SUDO
        );
        let script = &command.args[1];
        assert!(script.contains(&sudo) && script.ends_with(SLEEP_RULE));
        let script = script
            .replace(&sudo, "/usr/bin/install")
            .replace(SLEEP_RULE, &rule.to_string_lossy());
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = std::fs::read_to_string(&rule).unwrap();
        assert!(text.starts_with('#') && text.ends_with(&format!(" {SLEEP_GRANT}\n")));
        assert_eq!(text.lines().count(), 1);
    }

    /// The first ⌘⇧A asks for the password before away goes on, so typing
    /// it doesn't read as being back.
    #[test]
    fn the_first_away_asks_first() {
        NEEDS_PERMISSION.with(|n| n.set(true));
        let mut app = app(false);
        toggle_away(&mut app);
        assert!(sent(&mut app).is_empty());
        key(&mut app);
        assert!(sent(&mut app).is_empty());
        editor_closed(&mut app);
        assert_eq!(sent(&mut app), [(true, true)]);
        editor_closed(&mut app);
        assert!(sent(&mut app).is_empty(), "once");
        NEEDS_PERMISSION.with(|n| n.set(false));
    }

    #[test]
    fn the_prompts_name_each_token_in_turn() {
        assert_eq!(prompt_text(0).0, "Connect Slack · 1 of 3");
        assert!(prompt_text(2).1.starts_with("User token (xoxp-…)"));
    }
}
