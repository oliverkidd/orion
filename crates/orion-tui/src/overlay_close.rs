//! The three ways out of an OVERLAY, in one place.
//!
//! Every modal answers to Esc, to a CLICK OUTSIDE and to the HARDWIRED
//! UNLOCK. The Esc arms stay beside the rest of each overlay's keys, because
//! several of them are deliberately two-stage — the first press peels a
//! typed filter or an open submenu and only the second closes. The other two
//! exits live here: both need the same two facts about all sixteen
//! variants, the box the overlay was last drawn in and what has to be put
//! back when it goes, and spelling either of those out per variant is how
//! the list drifts.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};

use orion_core::protocol::ClientRequest;

use crate::app::{App, Overlay};

/// The box `overlay` was last drawn in.
///
/// `ui::draw_overlay` matches on a *clone* of `app.overlay`, so each arm
/// writes its rect back into the live overlay when it is done; a variant
/// that has not been drawn yet still holds the zero rect it was built with.
pub(crate) fn overlay_area(overlay: &Overlay) -> Rect {
    match overlay {
        Overlay::Menu(v) => v.area,
        Overlay::Confirm(v) => v.area,
        Overlay::Prompt(v) => v.area,
        Overlay::Help(v) => v.area,
        Overlay::Settings(v) => v.area,
        Overlay::Diff(v) => v.area,
        Overlay::Palette(v) => v.area,
        Overlay::Files(v) => v.area,
        Overlay::Grep(v) => v.area,
        Overlay::Tree(v) => v.area,
        Overlay::FileTabs(v) => v.area,
        Overlay::Usage(v) => v.area,
        Overlay::CleanWorktrees(v) => v.area,
        Overlay::OpenRepo(v) => v.area,
        Overlay::CloneRepo(v) => v.area,
        Overlay::Machines(v) => v.area,
        Overlay::AgentPresets(v) => v.area,
        Overlay::AgentPresetEditor(v) => v.area,
        Overlay::PullRequests(v) => v.area,
        Overlay::Linear(v) => v.area,
        Overlay::ProjectPicker(v) => v.area,
        Overlay::Onboard(v) => v.area,
        Overlay::WhatsNew(v) => v.area,
        Overlay::Autofix(v) => v.area,
        Overlay::Automations(v) => v.area,
        Overlay::Todos(v) => v.area,
        Overlay::WeekReview(v) => v.area,
        Overlay::Conflicts(v) => v.area,
        Overlay::Takeaways(v) => v.area,
        Overlay::RuleReview(v) => v.area,
    }
}

/// True when a left-click at `pos` landed outside the open overlay.
///
/// A zero-width box has never reached the screen, and without the guard
/// every click would count as outside it — which is what lets a test press
/// keys into a modal it never drew.
pub(crate) fn click_is_outside(overlay: &Overlay, pos: Position) -> bool {
    let area = overlay_area(overlay);
    area.width > 0 && !area.contains(pos)
}

/// Dismiss the open overlay after a click landed outside it — "exactly as
/// Esc would", which for half of them means running Esc itself: a CONFIRM
/// DIALOG cancels and lands back in the SETTINGS OVERLAY it came from, a
/// PROMPT DIALOG restores the warm slot's spec, the
/// AGENT PRESETS list in QUICK PROMPT picker mode hands the box back with
/// its text, and the PRESET EDITOR backs out to Settings → Presets.
pub(crate) fn click_outside(app: &mut App, out: &mut Vec<ClientRequest>) {
    match &app.overlay {
        None => {}
        // Closing the SETTINGS OVERLAY stamps the row to reopen on, however
        // it closes.
        Some(Overlay::Settings(_)) => crate::event_loop::close_settings(app),
        // A menu clicked away from goes outright rather than backing out one
        // submenu level at a time — but a picker opened from the QUICK
        // PROMPT still owes that box back.
        Some(Overlay::Menu(_)) => close_menu(app),
        // The PROJECT PICKER owes its box back, typed text and all — Esc
        // would only clear a typed query first.
        Some(Overlay::ProjectPicker(picker)) => {
            let back = picker.back.clone();
            app.overlay = None;
            crate::quick_prompt::reopen(app, back.launch, &back.text);
        }
        // Setup asking something backs out of the question, as its Esc does.
        Some(Overlay::Onboard(view)) if view.asking() => crate::onboard::back_out(app),
        Some(Overlay::Onboard(_)) => crate::onboard::dismiss(app),
        Some(Overlay::WhatsNew(_)) => crate::whats_new::dismiss(app),
        Some(Overlay::RuleReview(_)) => crate::rule_review::dismiss(app),
        // A DIFF VIEWER opened from the PULL REQUESTS MODAL is a level
        // inside it: the modal comes back on the row and tab it was on.
        Some(Overlay::Diff(view)) if view.back.is_some() => {
            if let Some(back) = view.back.clone() {
                crate::pr_modal::reopen(app, *back);
            }
        }
        // The CONFLICT RESOLVER is a level inside the modal it came from,
        // as the DIFF VIEWER is; its merge stays as it was left.
        Some(Overlay::Conflicts(_)) => crate::conflicts::back(app),
        // A TREE BROWSER opened to reveal a file goes back to what it was
        // opened over — a DIFF VIEWER read afresh, as it is after anything
        // that stood over it.
        Some(Overlay::Tree(view)) if view.back.is_some() => {
            let back = match app.overlay.take() {
                Some(Overlay::Tree(tree)) => tree.back,
                _ => None,
            };
            app.overlay = back.map(std::sync::Arc::unwrap_or_clone);
            crate::event_loop::reread_overlay(app);
        }
        // Nothing to unwind on the way out.
        Some(
            Overlay::Help(_)
            | Overlay::Diff(_)
            | Overlay::Palette(_)
            | Overlay::Files(_)
            | Overlay::Grep(_)
            | Overlay::Tree(_)
            | Overlay::FileTabs(_)
            | Overlay::Usage(_)
            | Overlay::CleanWorktrees(_)
            | Overlay::OpenRepo(_)
            | Overlay::CloneRepo(_)
            | Overlay::Machines(_),
        ) => app.overlay = None,
        // Confirm, Prompt, the AGENT PRESETS list and the PRESET EDITOR each
        // have a side effect on the way out that their own Esc already
        // spells out; none of the four stages it.
        Some(_) => crate::event_loop::handle_overlay_key(app, esc(), out),
    }
}

/// The HARDWIRED UNLOCK pressed with an overlay open: whatever is on screen
/// goes, in one press, from any state — a typed filter, an open submenu, a
/// live HOTKEY CAPTURE, the PRESET EDITOR nested over Settings. Returns
/// false when there was no overlay to close.
///
/// This is the exit that never stages and never hands anything back: its
/// whole contract is that a rebind, a nested modal or a half-typed field can
/// never trap the user, so it lands on the panels every time. Only the
/// cleanup that would otherwise leave the daemon or the config wrong still
/// runs.
///
/// The one exception is the FILE TABS: from their preview (and, one level
/// up, from the editor over them — `handle_editor_key` gets that press first)
/// Ctrl+Q steps back to the tab strip, and closes only from there — the set
/// of files an agent put in front of the user is not lost to the press
/// that leaves one of them. Nothing can trap the user in it: the strip's
/// Ctrl+Q is unconditional.
pub(crate) fn force_close(app: &mut App) -> bool {
    if let Some(Overlay::FileTabs(view)) = &mut app.overlay {
        if !view.on_tabs {
            view.on_tabs = true;
            return true;
        }
    }
    let Some(overlay) = &app.overlay else {
        return false;
    };
    // The one thing the unlock does hand back: a QUICK PROMPT's typed text,
    // parked as a DRAFT for the next box (`quick_prompt::open_box`) — from
    // the box itself and from a picker still holding it.
    let parked = quick_draft(overlay);
    match overlay {
        Overlay::Settings(_) => crate::event_loop::close_settings(app),
        Overlay::Onboard(_) => crate::onboard::dismiss(app),
        Overlay::WhatsNew(_) => crate::whats_new::dismiss(app),
        Overlay::RuleReview(_) => crate::rule_review::dismiss(app),
        _ => app.overlay = None,
    }
    if let Some(draft) = parked {
        app.quick_draft.park(draft);
    }
    true
}

/// The QUICK PROMPT text `overlay` is holding, as a DRAFT: the box's own,
/// or the box a picker opened from one still owes back
/// (`quick_prompt::held_return`).
fn quick_draft(overlay: &Overlay) -> Option<crate::quick_prompt::QuickDraft> {
    match overlay {
        Overlay::Prompt(prompt) => crate::quick_prompt::draft_of(prompt),
        other => crate::quick_prompt::draft_of_return(&crate::quick_prompt::held_return(other)?),
    }
}

/// Close a CONTEXT MENU from any depth, handing the QUICK PROMPT its box
/// back when the picker was opened from one that was up — not from `n`'s
/// NEW AGENT PICKER, which owes a box it never showed
/// (`QuickReturn::from_box`).
fn close_menu(app: &mut App) {
    let Some(Overlay::Menu(menu)) = &mut app.overlay else {
        return;
    };
    // The return trip is pinned to the root picker's rows, so walk up first.
    while let Some(parent) = menu.parent.take() {
        *menu = *parent;
    }
    // The list of browsers stood in for Settings.
    if menu.link_browser_of().is_some() {
        return crate::event_loop::reopen_settings(app);
    }
    let back = crate::event_loop::menu_quick_return(menu).filter(|back| back.from_box);
    app.overlay = None;
    if let Some(back) = back {
        crate::quick_prompt::reopen(app, back.launch, &back.text);
    }
}

fn esc() -> KeyEvent {
    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
}
