# Remote Machines, and away that keeps the Mac awake

## At a glance

**Solves:** reaching orion from another laptop is scattered, laggy and one-way, and a closed laptop falls asleep.

**Before → after**
- Setup: a Settings row plus a separate hosts list → one Remote Machines screen (`⌘⇧M`)
- Leaving the remote orion: the window closes → back in your own orion
- `⌘⇧A`: phone messages only → also stays awake, lid closed
- Redraws over SSH: up to 60 a second → 25, keys still instant
- Unchanged: sessions, plain `orion ssh`, what reaches your phone

**How**
- `machines.rs` (new): the screen, on Automations' two-pane layout; reuses `remote_access.rs` and `hosts.rs`
- `ssh.rs`, `main.rs`: orion waits for SSH, then reopens
- `stay_awake.rs` (new, daemon): follows the `⌘⇧A` flag in `away.rs`
- `pacing.rs`: a slower interval when remote

**Your calls**
- Lid shut: only `⌘⇧A` keeps it awake. Idle for 10 minutes keeps it awake with the lid open only
- One password prompt, once, then never again

**Watch**
- A closed, awake laptop in a bag gets warm and drains
- Daemon change: this upgrade restarts live sessions once

## Decisions already made

- The screen is called **Remote Machines** and is its own screen, not a Settings section.
- Mock-up: https://claude.ai/artifact/3DEAPwpJ4iJVhkw2X6wW51 (three screens: set up this Mac, pick a machine, connected).
- Links are not copied to the clipboard. Opening a remote orion's links in the laptop's own browser is a later stage, and is out of scope here.
- Remote Machines has no sleep switch. Sleep belongs to `⌘⇧A`.
- The dotfiles scripts `disable-sleep` and `enable-sleep` go as soon as orion does their job.
- `⌘⇧A` is the gate for a shut lid. Going away by idle time keeps the Mac working too, but shutting the lid then still sleeps it.

## Part 1: `⌘⇧A` keeps the Mac awake

### Behaviour

- `⌘⇧A` turns away on as it does today, and also runs `pmset disablesleep 1`. Once that has succeeded the footer says `Away · this Mac stays awake, safe to close the lid`. It must not say so before.
- Sleep goes back to normal on the first of:
  - a key pressed in an orion on the Mac itself, or `⌘⇧A` again there;
  - the Mac's screen being unlocked after having been locked.
- **A key pressed in an orion over SSH does not put sleep back.** Today the next key in any orion clears the away flag. If sleep followed that flag, the first key typed over SSH would let the closed Mac sleep and drop the connection. So staying awake is its own state, not `by_hand`. `⌘⇧A` over SSH doesn't either, for the same reason.
- If sleep was already disabled by something else, orion leaves it as it was, both on and off.
- Away by idle time takes a power assertion (`PreventUserIdleSystemSleep`), which stops the Mac dozing off but not the lid. The screen locking alone does nothing.

### Permission

`pmset disablesleep` needs root. The first `⌘⇧A` with no permission yet opens a terminal modal (`claude_accounts::run`, as `remote_access::sign_in` does) that installs `/etc/sudoers.d/orion-sleep`:

```
#<uid> ALL=(root) NOPASSWD: /usr/bin/pmset disablesleep 1, /usr/bin/pmset disablesleep 0
```

- Write it to a temp file, check it with `visudo -cf`, then `sudo install -o root -g wheel -m 0440`. Never install a file that failed the check.
- The rule covers those two exact commands and nothing else.
- Cancelled or refused: away still goes on as today, and the footer says the Mac will sleep with the lid closed. The next `⌘⇧A` asks again.
- Every later call is `sudo -n /usr/bin/pmset disablesleep 0|1`, which never prompts.

### Steps

1. `crates/orion-core/src/protocol.rs`: `AwayChanged` gains `#[serde(default)] awake: Awake` (`Off`, `On`, `Refused`, `Stuck`). `SetAway` gains `#[serde(default)] keep_awake: bool`, set by a TUI whose `app.is_remote` is true: clear away, but leave the Mac awake.
2. `crates/orion-daemon/src/stay_awake.rs`: the state and the `pmset` calls behind a small trait so tests use a fake. Read the current setting from `pmset -g` (`SleepDisabled`). Run commands off the async loop.
3. `crates/orion-daemon/src/away.rs`: `set_away_by_hand` drives it. While awake is on, read `read_signals().locked` every 10 s whether or not Slack is connected (today's `watch` loop reads only with Slack connected) and release on locked → unlocked.
4. Write a marker, `<data dir>/stay-awake`, before disabling sleep and remove it after restoring. On daemon start with the marker present, resume the state, so a daemon restart or crash never leaves the Mac awake with nothing watching.
5. `crates/orion-tui/src/phone.rs`: `toggle_away` and `note_key` send the new fields. A local key also releases when only `awake` is on (the by-hand flag may already have been cleared over SSH). Footer text comes from `away_changed`, not from the key press.
6. `crates/orion-tui/src/keymap.rs`: the **Away by hand** hint mentions staying awake, and has the words `sleep` and `awake` so the command palette finds it.
7. An environment switch, `ORION_STAY_AWAKE=0`, set by every e2e test; a `make dev` instance leaves sleep alone unless it is `1`.
8. Not macOS: the state stays `Off` and nothing runs.

## Part 2: the Remote Machines screen

1. `crates/orion-tui/src/machines.rs`: `Overlay::Machines`, laid out as `automations/view.rs` draws (`render_modal_frame`, `render_row_lines`, hint line on the border). It replaces `Overlay::Hosts` and `HostsView`; move the picker's tests over.
2. Left list: **This Mac**, then your other machines (saved ones and `remote_access` peers merged by name, online first, offline dimmed with when they were last seen), then **Add by address**.
3. **This Mac** page: the four steps (install Tailscale, sign in, allow Remote Login, connect). `Enter` does the next one through `remote_access::connect`. Below them, what to do on the other laptop and the `⌘⇧A` line. With all four done, the way to disconnect.
4. **A machine's** page: open, connection, login name, start folder.
   - Connection comes from `tailscale ping -c 3 <name>` (it stops at the first direct answer), on a thread, for online peers only: `via DERP` is relayed, anything else direct, with the time. Refresh every 20 s while the screen is open.
   - Login name and folder edit in place and save in `ssh_hosts.json` (`HostEntry.host` is already `user@host`). Matching a peer to a saved entry ignores the user, as `tailnet_hosts` does.
5. The list is worked out on every draw from the latest reading, not taken once as it opens. `remote_wake` already redraws when a reading lands.
6. `remote_access::Peer` gains `last_seen`; `parse` keeps offline peers.
7. `keymap.rs`: `Action::Hosts` keeps its id (`hosts`, so rebinds survive), becomes **Remote Machines** and defaults to `cmd+shift+m`.
8. Remove the REMOTE ACCESS section from Settings › Connections (`config.rs`, `ui.rs`, the `Connection::Remote` arms in `event_loop.rs`).

## Part 3: connecting and coming back

1. `Exit::Ssh` in `crates/orion/src/main.rs`: run `ssh` as a child, wait, then `orion_tui::relaunch()`. If it failed, what ssh said stays on screen until Enter. `orion ssh` typed in a shell keeps its `exec`.
2. While the child runs the parent must ignore SIGINT, as `ssh` owns the terminal, and restore the terminal modes before reopening, since a dropped connection leaves the remote orion's on.
3. `ssh.rs`: pass this machine's name as `$3`; the remote script exports it as `ORION_SSH_FROM`. An older remote orion ignores it.
4. With `app.is_remote` and `ORION_SSH_FROM` set, `ui.rs` keeps the top row for the bar: this machine's name, direct or relayed with the time, and `⌘⇧M back to <name>`. There `Action::Hosts` quits the remote TUI, leaving its daemon and sessions running. Without the variable there is no bar and the screen opens as usual.
5. The bar's time is a `tailscale ping` of the first address in `SSH_CONNECTION`, every 30 s, only for a tailnet address (`100.64.0.0/10`).

## Part 4: fewer redraws over SSH

`FramePacer::new` takes its interval: 16 ms locally, 40 ms with `app.is_remote`. `BURST` stays, so a key and its answer still paint back to back.

## Docs

`docs/keys.md`, `docs/configuration.md`, `docs/commands.md`, `docs/how-it-works.md` (phone bridge) and `ARCHITECTURE.md` (remote hosts, remote access and phone paths).

## Checks

Automated:

- `cargo test -p orion-core -p orion-daemon -p orion-tui` and `cargo test -p orion`
- A key over SSH leaves the Mac awake; a local key and an unlock release it; a refused permission leaves away on
- Sleep that was already disabled is left alone; a marker found at start is resumed
- Peers landing after the screen opened appear in it; offline peers are listed
- The remote interval holds under sustained output, and a key still paints at once

By hand, with the new build on both laptops:

1. `⌘⇧A`, give the password once, wait for the footer, close the lid on battery. After ten minutes connect from the other laptop, type, and check the connection holds.
2. `⌘⇧M` returns to the laptop's own orion. Turn its Wi-Fi off while connected: it also comes back, saying why.
3. Open the lid, unlock, and check `pmset -g | grep SleepDisabled` says `0`.
4. `⌘⇧A` a second time asks for no password.

## Last: remove the scripts

In `~/dotfiles`: delete `bin/disable-sleep` and `bin/enable-sleep`, their two lines of `lib/paths.sh`, and the `README.md` row, then the two links in `~/.local/bin`.
