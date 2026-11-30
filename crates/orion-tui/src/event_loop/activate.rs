//! What a row does once it is chosen — INPUT IS NOT ACTION.
//!
//! A row can be chosen three ways: Enter with the cursor on it, a click on
//! it, a second click on the row the cursor is already on. The three used
//! to be three implementations, each written where its event is read — the
//! key arm in `handle_overlay_key`, the click arm in `handle_mouse` — and
//! every feature added to one of them was a bug in the others until someone
//! noticed: Enter on a markdown file in the file finder opened the FILE
//! TABS reader while a click on the same row opened the raw editor; Enter
//! in the PR SESSION preset picker launched the PR SESSION while a click
//! launched a plain session into the ROOT WORKTREE.
//!
//! So the handlers only translate. A key arm and a click arm each say
//! *which row* (`list_hit::row_at` for the pointer) and then call the one
//! function here that says *what choosing it does*. Anything that closes a
//! modal, sends a request, spawns a process or moves a cursor as the result
//! of choosing a row belongs in this file (or, for a modal that lives in a
//! module of its own, in that module's single `activate_selected` / `Cmd`
//! executor — `preset_overlays`, `file_tabs`),
//! never inline in an input handler. `handle_mouse` holding an action of
//! its own is the smell to look for in review.

use super::{attach_now, jump_to_target, open_link, run_menu_action, Landing, SettingsCmd};
use crate::app::{
    App, ConfirmDialog, DiffFocus, DiffView, Focus, FollowUp, Overlay, PaletteTarget,
    PendingAction, SessionRow,
};
use orion_core::{AgentId, ClientRequest, SessionRef, WorktreeId};

/// A CONTEXT MENU row — Enter on the hovered row, a click on any: the menu
/// goes and the row's action runs. A row that is not there (a click on a
/// blank line) does nothing.
pub(super) fn menu_row(app: &mut App, index: usize, out: &mut Vec<ClientRequest>) {
    let Some(Overlay::Menu(menu)) = &app.overlay else {
        return;
    };
    let Some(action) = menu.items.get(index).map(|item| item.action.clone()) else {
        return;
    };
    app.overlay = None;
    run_menu_action(app, action, out);
}

/// The PALETTE's selected row — Enter, a click, `Ctrl+O`, `Ctrl+F`: the
/// palette goes and the panels land on the row's target. `landing` is how:
/// None is Enter's own rule (it lands on the row, and attaches a session
/// waiting on you), which a click follows too; the two chords name theirs.
pub(super) fn palette_row(app: &mut App, landing: Option<Landing>, out: &mut Vec<ClientRequest>) {
    let Some(Overlay::Palette(palette)) = &app.overlay else {
        return;
    };
    let Some(target) = palette.selected_target().cloned() else {
        return;
    };
    let landing = landing.unwrap_or_else(|| Landing::for_enter_on(app, &target));
    app.overlay = None;
    jump_to_target(app, target, landing, out);
}

/// The NEEDS YOU BOARD's card under the cursor — Enter, a click on it:
/// the palette goes and orion lands on what the card stands for, the way
/// a `⌘K` jump to it does — a session waiting on you attached, a Linear
/// issue open in the issues modal, a pull request on its row — and a pull
/// request of a repo orion has no project for, or a Slack message, in
/// the browser. A Slack card is marked done first, as `⌘D` marks it, so
/// it comes back only with a newer message — answering it in Slack can
/// go unheard. On `+N more` it unfolds the section, as → does.
pub(super) fn needs_you_card(app: &mut App, out: &mut Vec<ClientRequest>) {
    use crate::needs_you::board::Slot;
    use crate::needs_you::model::CardTarget;
    let Some(Overlay::Palette(palette)) = &mut app.overlay else {
        return;
    };
    let card = match palette.board.selected_slot() {
        Some(Slot::More(section)) => {
            palette.board.expand(section);
            return;
        }
        Some(Slot::Card(_)) => palette.board.selected().cloned(),
        Some(Slot::Meeting(_)) => {
            if let Some(row) = palette.board.selected_meeting().cloned() {
                crate::needs_you::meetings::enter(app, &row);
            }
            return;
        }
        None => None,
    };
    let Some(card) = card else {
        return;
    };
    let jump = match card.target {
        CardTarget::Session(id) => PaletteTarget::Session(id),
        CardTarget::LinearIssue { project, id } => PaletteTarget::LinearIssue { project, id },
        CardTarget::PullRequest {
            project: Some(project),
            url,
        } if app
            .open_prs
            .get(&project)
            .is_some_and(|open| open.list.iter().any(|pr| pr.url == url)) =>
        {
            PaletteTarget::PullRequest { project, url }
        }
        CardTarget::PullRequest { url, .. } => {
            app.overlay = None;
            open_link(app, &url, None, out);
            return;
        }
        // Its link, from Slack once; it opens when Slack gives it.
        CardTarget::SlackMessage { channel, ts, .. } => {
            crate::needs_you::done(app);
            app.overlay = None;
            if let Some(url) = crate::needs_you::slack::permalink(app, &channel, &ts) {
                open_link(app, &url, None, out);
            }
            return;
        }
        // A meeting's TAKEAWAYS SCREEN, or — couldn't be read — a read again.
        CardTarget::Meeting { id } => {
            app.overlay = None;
            crate::automations::meeting_takeaways::open(app, &id, false);
            return;
        }
        // A factory card's buttons, as a menu in the board's place.
        CardTarget::Factory { key } => {
            app.overlay = None;
            crate::needs_you::factory::open_menu(app, &key);
            return;
        }
    };
    let landing = Landing::for_enter_on(app, &jump);
    app.overlay = None;
    jump_to_target(app, jump, landing, out);
}

/// A destination of the HOSTS PICKER — Enter on a row, a click on one,
/// Enter on a typed destination: orion leaves this machine's UI for a
/// fresh `orion ssh` at it (the daemon and its sessions stay up).
pub(super) fn host(app: &mut App, entry: crate::hosts::HostEntry) {
    app.overlay = None;
    app.pending_ssh = Some(entry);
    app.should_quit = true;
}

/// Move the DIFF modal's file cursor to `index` (clamped) and read that
/// file's diff when the cursor actually moved — ↑/↓ and a click on a file
/// row alike.
pub(super) fn diff_file(view: &mut DiffView, index: i64) {
    if view.select(index) {
        crate::git_diff::load_selected_diff(view);
    }
}

/// A row of the DIFF modal's file list chosen — a click on it: the cursor
/// lands there, and a tree directory's row folds or unfolds as well. The
/// keys are the file list's from then on, wherever they were.
pub(super) fn diff_row(view: &mut DiffView, index: i64) {
    view.focus = DiffFocus::Files;
    let moved = view.select(index);
    if view.toggle_dir(view.cursor()) || moved {
        crate::git_diff::load_selected_diff(view);
    }
}

/// `Enter` on the file list, or a second click on the cursor's row: a
/// tree directory folds or unfolds; a file hands the keys to its diff, to
/// be read with `↑`/`↓`.
pub(super) fn diff_file_chosen(view: &mut DiffView) {
    if view.selected_dir().is_some() {
        diff_row(view, view.cursor() as i64);
    } else if view.selected_file().is_some() {
        view.focus = DiffFocus::Diff;
    }
}

/// `→` / `←` in the DIFF modal's tree: open or fold the directory under the
/// cursor, stepping into an open one or out to the parent's row, and read
/// whatever the cursor came to rest on.
pub(super) fn diff_tree_step(view: &mut DiffView, inward: bool) {
    let moved = if inward {
        view.expand_selected()
    } else {
        view.collapse_selected()
    };
    if moved {
        crate::git_diff::load_selected_diff(view);
    }
}

/// `Ctrl+t` in the DIFF modal: the file list's other shape. The cursor
/// keeps its file, and its place in the diff with it; only a cursor that
/// had to move — off a directory's row, which the flat list has none of —
/// reads a diff.
pub(super) fn diff_tree_toggled(view: &mut DiffView) {
    if view.toggle_tree() {
        crate::git_diff::load_selected_diff(view);
    }
}

/// The DIFF modal's filter text changed — typed, pasted, or cleared by
/// Esc: the file list narrows, and when that moved the cursor onto another
/// file its diff is read.
pub(super) fn diff_filter_changed(view: &mut DiffView) {
    if view.apply_filter() {
        crate::git_diff::load_selected_diff(view);
    }
}

/// Move the DIFF modal's COMMIT LIST cursor to `index` (clamped) and put
/// up what that changes — ↑/↓ on the focused list, a click on a row.
pub(super) fn diff_commit(view: &mut DiffView, index: i64) {
    let Some(list) = &mut view.commits else {
        return;
    };
    if list.select(index) {
        crate::commit_list::show_selected(view);
    }
}

/// `⇧←` / `⇧→`, from wherever the keys are: with nothing ticked, the next
/// commit down — older — or up — newer; with ticks, the step before or
/// after (`CommitList::step_by`).
pub(super) fn diff_commit_step(view: &mut DiffView, older: bool) {
    let Some(list) = &mut view.commits else {
        return;
    };
    if list.step_by(older) {
        crate::commit_list::show_selected(view);
    }
}

/// `Space` on the COMMIT LIST: tick the cursor's row, or untick it.
pub(super) fn diff_tick(view: &mut DiffView) {
    let Some(list) = &mut view.commits else {
        return;
    };
    list.toggle_tick();
    crate::commit_list::show_selected(view);
}

/// `^A` on the COMMIT LIST: every commit ticked, or none.
pub(super) fn diff_tick_all(view: &mut DiffView) {
    let Some(list) = &mut view.commits else {
        return;
    };
    list.tick_all();
    crate::commit_list::show_selected(view);
}

/// `Enter` on the focused COMMIT LIST, or a second click on its row: the
/// `older` row reads the next page; any other is up already, so the keys
/// go on to its files.
pub(super) fn diff_commit_chosen(view: &mut DiffView) {
    let Some(list) = &view.commits else {
        return;
    };
    if list.selected_row() == Some(crate::commit_list::Row::Older) {
        crate::commit_list::show_selected(view);
    } else {
        view.focus = DiffFocus::Files;
    }
}

/// A click on a COMMIT LIST row: on its box, `Space` there — the row
/// ticked or unticked; anywhere else the arrows landing there, or, on the
/// row the cursor is already on, `Enter` on it. The list takes the keys.
pub(super) fn diff_commit_row(view: &mut DiffView, index: usize, on_box: bool) {
    let already = view.focus == DiffFocus::Commits
        && view
            .commits
            .as_ref()
            .is_some_and(|list| list.selected == index);
    view.focus = DiffFocus::Commits;
    if on_box {
        diff_commit(view, index as i64);
        diff_tick(view);
    } else if already {
        diff_commit_chosen(view);
    } else {
        diff_commit(view, index as i64);
    }
}

/// `Tab` / `⇧Tab`: the keys to the next panel, in reading order — the
/// COMMIT LIST, the files, the diff — and round again.
pub(super) fn diff_focus_next(view: &mut DiffView, forward: bool) {
    view.focus = view.next_focus(forward);
}

/// What Enter means on the SETTINGS OVERLAY's selected row, and so what a
/// second click on it means: a hotkey row starts a rebind, any other
/// applies the setting (toggles it, opens its box, cycles it in place).
pub(super) fn settings_row_cmd(hotkeys: bool, selected: usize) -> SettingsCmd {
    if hotkeys {
        SettingsCmd::Nudge
    } else {
        SettingsCmd::Apply(selected, 0)
    }
}

/// Enter on the WORKTREES PANEL's row — and a double-click on it: a pull
/// request leads out of orion, so it is handed to the browser and the
/// cursor stays put; a checkout hands FOCUS one column right, to its
/// sessions.
pub(super) fn worktrees_row(app: &mut App, out: &mut Vec<ClientRequest>) {
    let link = app.selected_worktree_pr().map(|pr| pr.url.clone());
    match link {
        Some(url) => open_link(app, &url, None, out),
        None => app.focus = Focus::Sessions,
    }
}

/// Attach `sref` and step into it — Enter on a session row, a double-click
/// on one, **Attach** in its CONTEXT MENU: the pane shows the session, takes
/// FOCUS and the input lock.
pub(super) fn attach(app: &mut App, sref: SessionRef, out: &mut Vec<ClientRequest>) {
    attach_now(app, sref, out);
    app.focus = Focus::Terminal;
    app.term_locked = true;
}

/// The FOLLOW-UP CHEVRON chosen — `Space` on the card, a click on the
/// chevron itself, **Follow-up prompt** in the row's CONTEXT MENU: the
/// selected session card expands into its FOLLOW-UP COMPOSER, or folds back
/// up if it is the one already open. Expanding another card closes the
/// first: the box owns the keyboard while it is up, and two of them would
/// leave no saying which.
///
/// Carries no id, like `ViewPrDiff`: the card is the selection, and the
/// click path moves the cursor onto the row before it gets here, so all
/// three routes read the same row.
pub(super) fn follow_up(app: &mut App) {
    let Some(row) = app.selected_session_row() else {
        return;
    };
    if let SessionRow::Agent(a) = &row {
        if app.follow_up.as_ref().is_some_and(|f| f.agent == a.id) {
            app.follow_up = None;
            app.dirty = true;
            return;
        }
    }
    if !app.takes_follow_up(&row) {
        return;
    }
    let SessionRow::Agent(a) = row else {
        return;
    };
    app.follow_up = Some(FollowUp {
        agent: a.id,
        input: crate::text_input::TextInput::multiline(),
    });
    app.focus = Focus::Sessions;
    app.dirty = true;
}

/// Bring an archived agent back — `u` on its row, **Unarchive** in its
/// CONTEXT MENU.
pub(super) fn unarchive(app: &mut App, id: AgentId, out: &mut Vec<ClientRequest>) {
    super::optimistic::set_archived(app, id, false, out);
}

/// Ask before a checkout is deleted from disk — `d` on its row, **Delete
/// worktree** in its CONTEXT MENU or on its key (`⌘⌫`). One gate and one
/// wording for all: the ROOT WORKTREE is never deleted, a stand-in git is
/// still cutting has nothing on disk yet, and the confirm says how many
/// live sessions go down with the checkout, and names them. The menu used
/// to build a confirm of its own, which left that warning out.
pub(super) fn delete_worktree(app: &mut App, id: &WorktreeId) {
    let Some(w) = app.tree.worktrees.iter().find(|w| &w.id == id) else {
        return;
    };
    if w.is_main || app.is_placeholder_worktree(id) {
        return;
    }
    // The live sessions that go down with it, named under the question.
    let doomed: Vec<String> = app
        .tree
        .agents
        .iter()
        .filter(|a| &a.worktree_id == id && !a.archived)
        .map(|a| a.name.clone())
        .chain(
            app.tree
                .terminals
                .iter()
                .filter(|t| &t.worktree_id == id)
                .map(|t| t.name.clone()),
        )
        .collect();
    let mut message = format!(
        "Delete worktree '{}' from disk? {} session(s) will be killed.",
        w.branch,
        doomed.len()
    );
    // The changes the last read of the checkout found, said up front. The
    // delete still goes unforced: the daemon reads it again and asks
    // before anything is lost, the files written since included.
    if let Some(&(Some(files @ 1..), _)) = app.worktree_changes.get(id) {
        message.push_str(&format!(
            "\nIt has {files} uncommitted or untracked file(s); you'll be asked before they're lost."
        ));
    }
    if !doomed.is_empty() {
        message.push('\n');
        message.push_str(&super::bulk_confirm_listing(&doomed));
    }
    app.overlay = Some(Overlay::Confirm(ConfirmDialog {
        title: "Delete worktree".into(),
        message,
        action: PendingAction::DeleteWorktree(id.clone()),
        area: ratatui::layout::Rect::default(),
    }));
}
