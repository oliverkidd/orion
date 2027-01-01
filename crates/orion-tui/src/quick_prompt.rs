//! The QUICK PROMPT: the hotkey that opens a task box anywhere in the TUI
//! and launches an AGENT on what you type, without walking the NEW AGENT
//! PICKER first. The two are the two ways to start an agent: `p` starts
//! one on a typed task, `n` starts one bare — a harness pick, and the first
//! prompt typed in the CLI — so the picker never ends in this box.
//!
//! What lives here is the launch spec — [`QuickLaunch`]: which AGENT KIND
//! and MODEL / EFFORT the `quick_prompt_kind` SETTING resolves to, which
//! AGENT PRESET (if any) wraps the text, and the [`QuickTarget`] it lands
//! in — the selected WORKTREE, or one that does not exist yet — plus the
//! two pickers that rewrite it for one launch (`Tab`, `⌘U` / `^X`) and
//! the [`QuickReturn`] they — and the box's other pickers, the worktree
//! one whose first row is a fresh worktree among them — carry so the
//! round trip loses neither the spec nor the typed text. The dialog
//! itself is an ordinary multi-line
//! `PromptDialog` (`PromptKind::QuickPrompt`) drawn by `ui::draw_overlay`,
//! and the create it ends in goes through `event_loop::create_agent` like
//! every other session, with the composed text as the STARTING PROMPT
//! (`event_loop::quick_launch` holds that last step). A box opened on a
//! PROJECT OPEN PRS GROUP row (`e` there, through the preset picker) is
//! the same box for a PR SESSION: it carries the pull request
//! ([`QuickLaunch::pr`]) and ends in a `CreatePrAgent` instead.
//!
//! A box closed without launching does not take what was typed with it:
//! Esc, a click outside and the HARDWIRED UNLOCK park it as a
//! [`QuickDraft`] (`App::quick_draft`), and the next box opened at the same
//! place — the same worktree, or a fresh one in the same project — takes it
//! back ([`open_box`]), as does an empty box re-aimed there ([`re_aim`]).
//! Nor does a window closed with the box up: the text is the SAVED DRAFT on disk as it is typed (`saved_draft`), and a fresh
//! box at that place after a restart opens on it.

use crate::agent_presets::AgentPreset;
use crate::app::{App, Focus, Overlay, PromptDialog, PromptKind};
use crate::config::{fit_effort, Config};
use crate::pull_request::{OpenPr, PrLaunch};
use crate::saved_draft::DraftPlace;
use crate::text_input::TextInput;
use orion_core::{AgentKind, AgentMode, ProjectId, SessionRef, WorktreeId};

/// Where a QUICK PROMPT launch lands.
#[derive(Debug, Clone, PartialEq)]
pub enum QuickTarget {
    /// The WORKTREE selected when the box opened.
    Worktree(WorktreeId),
    /// A WORKTREE that does not exist yet — `p` on the WORKTREES PANEL.
    /// Enter cuts `branch` off the PROJECT's fetched default base first
    /// (`ClientRequest::CreateWorktree`), and the launch follows into the
    /// checkout the DAEMON made once its Ack lands.
    ///
    /// `existing` is a branch that is already there — a WORKTREE PICKER
    /// branch row, local or only on `origin` — checked out as it is
    /// rather than cut fresh (`CreateWorktree::existing`).
    NewWorktree {
        project: ProjectId,
        branch: String,
        existing: bool,
    },
}

/// What heads the Linear issues a typed task gets appended: their full
/// text follows, and the session may have no Linear access of its own.
const LINEAR_ISSUES_HEADING: &str =
    "The Linear issues, in full — everything you need is here, no Linear access required:";

/// Everything one QUICK PROMPT will launch with. Resolved from the config
/// when the box opens and rewritten in place by the box's own pickers —
/// `Tab` (harness, then MODEL / EFFORT), `⌘U` / `^X` (an AGENT PRESET) and
/// `⇧Tab` (the mode).
/// Per-dialog: none of it is written back to CONFIG.JSON, so the next `p`
/// starts from the `quick_prompt_kind` SETTING again.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickLaunch {
    pub target: QuickTarget,
    pub kind: AgentKind,
    /// Registry id when `kind` is [`AgentKind::Custom`].
    pub custom: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The AGENT PRESET `⌘U` / `^X` picked: its text, the typed text at
    /// its `{task}`, is the STARTING PROMPT, and it pins the harness.
    /// `Tab` picking a harness clears it — a launch spec has one source.
    /// Boxed, so every prompt kind is not as large as a preset.
    pub preset: Option<Box<AgentPreset>>,
    /// The pull request this launch is for, when the box was opened from
    /// a pull request (`Enter` on it, or a preset picked for it): named in the title and
    /// the header's worktree field, and sent to the DAEMON as a PR SESSION
    /// (`CreatePrAgent`) — it runs in the PROJECT's checkout of the PR's
    /// head branch, reused when one is there and cut by the DAEMON
    /// otherwise, never in `target`, which only names the PROJECT (its
    /// ROOT WORKTREE). Kept across the box's pickers — the harness and
    /// the preset change what runs, not what it is for; the WORKTREE
    /// PICKER is refused, the checkout being the DAEMON's to pick.
    pub pr: Option<PrLaunch>,
    /// The LINEAR issues this launch fixes together, when the box was
    /// opened from ⌘L: named in the title, the name of the worktree a
    /// fresh checkout gets, and — once Enter sends it — remembered with
    /// that branch (`linear::LinkStore`) so the pull request it opens is
    /// attached to every one of them. Kept across the box's pickers, as
    /// the pull request is; `^P` is refused, the issues being this
    /// project's.
    pub linear: Option<crate::linear::LinearBatch>,
    /// The TODO this launch is sent at, when the box was opened from the
    /// TODOS MODAL: its Ack writes the new session onto the item
    /// (`todos::agent_started`). Kept across the box's pickers, as the
    /// pull request is.
    pub todo: Option<crate::todos::TodoRef>,
    /// The mode the CLI starts in — edit, plan or ask — stepped by Cycle
    /// `⇧Tab` — as in Claude Code and Cursor — or a click on the header's
    /// `mode` field, among
    /// the ones the harness has ([`QuickLaunch::modes`]). Per box, as the
    /// harness pick is: every box opens on edit, the mode every CLI starts
    /// in, so a plan launch is always one somebody asked for.
    pub mode: AgentMode,
    /// The modal the box was opened over — `Enter` / `p` in the PULL
    /// REQUESTS MODAL, the LINEAR VIEW or the TODOS MODAL — which it
    /// stands on rather than takes away: drawn under the box, and put back
    /// when the box goes without launching. A launch closes it, the new
    /// session's card being what there is to see. Kept across the box's
    /// pickers, as the pull request is.
    pub under: Option<ModalUnder>,
    /// The AUTOMATION firing this launch with nobody at a box
    /// (`automations::launch_in_new_worktree`): the session is tagged with
    /// it, nothing on screen moves, and a refusal brings no box back.
    pub automation: Option<crate::automations::Automation>,
}

/// A modal a QUICK PROMPT box stands on ([`QuickLaunch::under`]), as it
/// stood when the box went up: its cursor, and the rects it was drawn in.
/// The rows are the [`App`]'s, so it is drawn fresh under the box.
#[derive(Debug, Clone, PartialEq)]
pub enum ModalUnder {
    PullRequests(Box<crate::pr_modal::PullRequestsView>),
    Linear(Box<crate::linear::LinearView>),
    Todos(Box<crate::todos::TodoView>),
}

impl ModalUnder {
    /// The modal `overlay` is, when it is one a box can stand on.
    pub fn of(overlay: Option<&Overlay>) -> Option<Self> {
        match overlay? {
            Overlay::PullRequests(view) => Some(Self::PullRequests(Box::new(view.clone()))),
            Overlay::Linear(view) => Some(Self::Linear(Box::new(view.clone()))),
            Overlay::Todos(view) => Some(Self::Todos(Box::new(view.clone()))),
            _ => None,
        }
    }

    /// Put the modal back up, on the row it was left on.
    pub fn reopen(self, app: &mut App) {
        match self {
            Self::PullRequests(view) => crate::pr_modal::reopen(app, *view),
            Self::Linear(view) => crate::linear::reopen(app, *view),
            Self::Todos(view) => crate::todos::reopen(app, *view),
        }
    }
}

/// The modal under `overlay`: the box's own, or the one under the box a
/// picker opened from it is drawn over — `Tab`'s harness list, `^P`'s
/// PROJECT PICKER, `^X`'s AGENT PRESETS — so the layers stay put
/// while the box's spec is rewritten.
pub(crate) fn modal_under(overlay: &Overlay) -> Option<ModalUnder> {
    match overlay {
        Overlay::Prompt(prompt) => match &prompt.kind {
            PromptKind::QuickPrompt(launch) => launch.under.clone(),
            _ => None,
        },
        Overlay::Autofix(form) => form.under.clone().map(ModalUnder::PullRequests),
        other => held_return(other)?.launch.under,
    }
}

/// The box a picker `overlay` owes back, when it is one opened for a QUICK
/// PROMPT launch — the menus pin it to their root rows, so a nested
/// submenu is reached through its parent.
pub(crate) fn held_return(overlay: &Overlay) -> Option<QuickReturn> {
    match overlay {
        Overlay::ProjectPicker(picker) => Some(picker.back.clone()),
        Overlay::AgentPresets(view) => view.quick.clone(),
        Overlay::Menu(menu) => {
            let mut menu = menu;
            loop {
                if let Some(back) = crate::event_loop::menu_quick_return(menu) {
                    return Some(back);
                }
                menu = menu.parent.as_ref()?;
            }
        }
        _ => None,
    }
}

/// A refused launch's box coming back (`event_loop::reopen_prompt_with`)
/// stands on the modal it was opened over only while one is still up —
/// that one, its cursor where it is now. Once the modal has closed, the
/// box comes back on its own rather than raising it again.
pub(crate) fn restack(app: &App, launch: &mut QuickLaunch) {
    if launch.under.is_some() {
        launch.under = ModalUnder::of(app.overlay.as_ref());
    }
}

/// What a picker for a QUICK PROMPT launch carries, so the trip loses
/// nothing: the launch as it stood, the text typed so far, and whether a
/// box was up to come back to.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickReturn {
    pub launch: QuickLaunch,
    pub text: String,
    /// Was the box up when the picker opened (`Tab` / `^X` in it)?
    /// Esc puts the box back only then. A picker reached with no box up —
    /// the palette's **Agent presets** on a pull request — closes on Esc
    /// instead, as the launcher does: it used to put up an empty box
    /// nobody asked for. A pick opens the box either way.
    pub from_box: bool,
    /// The agent's pane the picker was opened from (`⌘U` in a LOCKED PANE),
    /// when the pick is pasted at that agent's caret rather than put on a
    /// launch. `launch` then only names the checkout; no box comes back.
    pub into_pane: Option<SessionRef>,
}

impl QuickReturn {
    /// `launch` with nothing typed, reached with no box up — so Esc closes
    /// the picker rather than putting a box back.
    pub fn fresh(launch: QuickLaunch) -> Self {
        Self {
            launch,
            text: String::new(),
            from_box: false,
            into_pane: None,
        }
    }
}

/// A QUICK PROMPT box abandoned with something typed in it: the launch as
/// it stood and the field itself — text, caret and scroll. Nothing typed
/// into the box is lost to the press that closes it; the draft waits in
/// `App::quick_draft` for the next box at its place ([`open_box`]).
#[derive(Debug, Clone)]
pub struct QuickDraft {
    pub launch: QuickLaunch,
    pub input: TextInput,
}

/// The parked DRAFTS: one slot per place a box is aimed at
/// ([`DraftPlace`] — a worktree, or a fresh one in a project), in memory
/// only; the SAVED DRAFT is what outlives the process. A box takes its own
/// place's slot and nobody else's: what was typed for one checkout never
/// turns up in another's box. Taking empties the slot, so a draft is
/// restored once — cleared out of the box it lands in and sent on Enter,
/// or abandoned again and parked again.
#[derive(Debug, Clone, Default)]
pub struct QuickDrafts(std::collections::HashMap<DraftPlace, QuickDraft>);

impl QuickDrafts {
    /// Park `draft` in its box's place, over whatever was parked there.
    pub fn park(&mut self, draft: QuickDraft) {
        self.0.insert(DraftPlace::of(&draft.launch.target), draft);
    }

    /// The draft parked at the place `target` is in, taken out of its slot.
    pub fn take(&mut self, target: &QuickTarget) -> Option<QuickDraft> {
        self.0.remove(&DraftPlace::of(target))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// The DRAFT a box on its way out leaves behind: a QUICK PROMPT with
/// something other than whitespace in it. Every other prompt leaves
/// nothing, and so does an empty box — closing one is a change of mind,
/// and parking it would drop the draft the slot already holds.
pub(crate) fn draft_of(prompt: &PromptDialog) -> Option<QuickDraft> {
    let PromptKind::QuickPrompt(launch) = &prompt.kind else {
        return None;
    };
    (!prompt.input.trim().is_empty()).then(|| QuickDraft {
        launch: launch.clone(),
        input: prompt.input.clone(),
    })
}

/// The DRAFT a picker closed from under the box leaves behind: the box it
/// owed back, with the text that was in it. The HARDWIRED UNLOCK is the
/// only way out of a picker that does not hand the box back itself.
pub(crate) fn draft_of_return(back: &QuickReturn) -> Option<QuickDraft> {
    (!back.text.trim().is_empty()).then(|| QuickDraft {
        launch: back.launch.clone(),
        input: TextInput::multiline_with_text(back.text.clone()),
    })
}

/// Open a fresh QUICK PROMPT box on `launch`, taking back the DRAFT the
/// last box abandoned at the same place left — every way into the box but
/// the ones that carry their own text (a picker's return trip, a refused
/// create) comes through here.
///
/// Only a draft parked at this box's place comes back: the same worktree,
/// or a fresh worktree in the same project. Its text always does; the spec
/// comes back with it only when the parked box was aimed alike
/// ([`QuickLaunch::aimed_like`]) — coming back to the same box is coming
/// back to the harness or AGENT PRESET picked in it, while a box for
/// another issue or pull request keeps the spec it was opened with. Either
/// way the slot is emptied: the draft is in this box now, and clearing it
/// here and pressing Esc is how it is thrown away. With the slot empty —
/// after a restart, a window closed on the box — the text comes back from
/// the place's SAVED DRAFT on disk instead (`saved_draft::restore`), caret
/// at its end; either way the box says `draft restored`.
pub(crate) fn open_box(app: &mut App, launch: QuickLaunch) {
    let (launch, restored) = match app.quick_draft.take(&launch.target) {
        // What the box stands on is where it is opened now, never where
        // the parked one was.
        Some(draft) if draft.launch.aimed_like(&launch) => (
            QuickLaunch {
                under: launch.under,
                ..draft.launch
            },
            Some(draft.input),
        ),
        Some(draft) => (launch, Some(draft.input)),
        None => {
            let restored = crate::saved_draft::restore(app, &launch.target);
            (launch, restored)
        }
    };
    let (launch, moved) = off_a_spent_default(app, launch);
    crate::event_loop::open_prompt(app, PromptKind::QuickPrompt(launch));
    put_restored(app, restored);
    if let (Some(moved), Some(Overlay::Prompt(prompt))) = (moved, &mut app.overlay) {
        prompt.label = format!("{moved} · {}", prompt.label);
    }
}

/// USAGE-AWARE LAUNCHING: a box opening on the `⌘N` account while that
/// account is at its limit — a session on it stopped there, or nothing
/// left at the last reading ([`crate::usage::Headroom::spent`]) — opens
/// on the first other Claude account switched on that is not, and says
/// so (`Riplo is at its limit, resets in 2h · on Personal`). A box with
/// an AGENT PRESET of its own keeps what the preset pins; with no other
/// account to go to, it stays where it was.
fn off_a_spent_default(app: &App, launch: QuickLaunch) -> (QuickLaunch, Option<String>) {
    let cfg = Config::load();
    let default = cfg.quick_prompt_harness();
    let id = |kind: AgentKind, custom: Option<&str>| {
        orion_core::harness::registry_id(kind, custom).to_string()
    };
    let spent = |kind: AgentKind, custom: Option<&str>| {
        crate::usage::headroom(app, &id(kind, custom)).filter(|room| room.spent())
    };
    let on_default = (launch.kind, launch.custom.clone()) == default;
    let preset_pins = launch.preset.as_ref().is_some_and(|p| !p.follows_box());
    let Some(room) =
        spent(launch.kind, launch.custom.as_deref()).filter(|_| on_default && !preset_pins)
    else {
        return (launch, None);
    };
    let Some((kind, custom)) = claude_accounts_on(&cfg).into_iter().find(|(kind, custom)| {
        (*kind, custom.clone()) != default && spent(*kind, custom.as_deref()).is_none()
    }) else {
        return (launch, None);
    };
    let from = harness_name(launch.kind, launch.custom.as_deref());
    let to = harness_name(kind, custom.as_deref());
    let resets = room
        .resets_in(orion_core::clock::now_secs() as i64)
        .map(|resets| format!(", resets in {resets}"))
        .unwrap_or_default();
    let note = format!("{from} is at its limit{resets} · on {to}");
    (launch.on_harness(kind, custom, &cfg), Some(note))
}

/// The Claude accounts the box can launch on, in the pickers' order.
fn claude_accounts_on(cfg: &Config) -> Vec<(AgentKind, Option<String>)> {
    cfg.offered_harnesses()
        .into_iter()
        .filter(|(kind, custom)| {
            cfg.effective_harness(*kind, custom.as_deref())
                .is_claude_account()
        })
        .collect()
}

/// The harnesses the box can launch on, when every one is a Claude
/// account and there is more than one: `Tab` then steps between them in
/// place rather than opening the picker.
fn claude_accounts_only(cfg: &Config) -> Option<Vec<(AgentKind, Option<String>)>> {
    let accounts = claude_accounts_on(cfg);
    (accounts.len() > 1 && accounts.len() == cfg.offered_harnesses().len()).then_some(accounts)
}

/// Put a restored draft's field into the box [`open_box`] or
/// [`open_picked_box`] just opened, marked so its explanation line says
/// so.
fn put_restored(app: &mut App, restored: Option<TextInput>) {
    if let (Some(input), Some(Overlay::Prompt(prompt))) = (restored, &mut app.overlay) {
        prompt.input = input;
        prompt.draft_restored = true;
    }
}

/// Open the box a picker reached with NO box up owes — `n`'s NEW AGENT
/// PICKER (`QuickReturn::from_box` false): the pick is the spec, and the
/// DRAFT the last abandoned box left hands back its text alone. The
/// harness was chosen a moment ago, on purpose, so no parked spec
/// overrides it the way [`open_box`]'s same-aim rule would; the place's
/// slot is emptied all the same, the text being in this box now. An empty
/// slot falls back to the place's SAVED DRAFT, as [`open_box`]'s does. An
/// empty box re-aimed ([`re_aim`]) comes back through here too, on the
/// spec it had.
pub(crate) fn open_picked_box(app: &mut App, launch: QuickLaunch) {
    let restored = match app.quick_draft.take(&launch.target) {
        Some(draft) => Some(draft.input),
        None => crate::saved_draft::restore(app, &launch.target),
    };
    crate::event_loop::open_prompt(app, PromptKind::QuickPrompt(launch));
    put_restored(app, restored);
}

/// Put the box back aimed somewhere else — a WORKTREE PICKER or PROJECT
/// PICKER row picked over it. What was typed goes along; an empty box
/// takes the DRAFT waiting at the new place instead, its text alone, as
/// [`open_picked_box`] does. The box always opens on the checkout under
/// the cursor, so this is how a prompt left in a `+ new worktree` box is
/// come back to.
pub(crate) fn re_aim(app: &mut App, launch: QuickLaunch, text: &str) {
    if text.trim().is_empty() {
        open_picked_box(app, launch);
    } else {
        reopen(app, launch, text);
    }
}

/// What the box calls the harness it launches: its id — `claude`, a
/// custom entry's — or, for a CLAUDE ACCOUNT on a machine with more than
/// one, the email it is signed in as
/// ([`crate::claude_accounts::short_name`]).
pub fn harness_name(kind: AgentKind, custom: Option<&str>) -> String {
    crate::claude_accounts::short_name(kind, custom)
        .unwrap_or_else(|| orion_core::harness::registry_id(kind, custom).to_string())
}

impl QuickLaunch {
    /// The launch the `quick_prompt_kind` SETTING describes: that harness
    /// plus its own MODEL / EFFORT defaults from Settings, no preset.
    /// A Cursor effort is re-fitted to the configured family, as every
    /// other launch surface does — the daemon joins the two into one
    /// `--model` id.
    pub fn from_config(target: QuickTarget, cfg: &Config) -> Self {
        // A CLAUDE ACCOUNT named there launches on its own defaults, which
        // `of_kind` reads off its registry row.
        let (kind, custom) = cfg.quick_prompt_harness();
        if custom.is_some() {
            return Self::of_kind(target, kind, custom, None, None, cfg);
        }
        Self::of_kind(
            target,
            kind,
            None,
            cfg.default_model(kind),
            cfg.default_effort(kind),
            cfg,
        )
    }

    /// The launch a picked harness (and optional MODEL / EFFORT choice)
    /// describes: anything left unpicked falls back to that kind's
    /// configured default, and the effort is fitted to the model.
    pub fn of_kind(
        target: QuickTarget,
        kind: AgentKind,
        custom: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        cfg: &Config,
    ) -> Self {
        // Defaults resolve from the registry descriptor: its own model
        // default, and its effort default fitted to the model.
        let descriptor = cfg.effective_harness(kind, custom.as_deref());
        let model = model.or_else(|| descriptor.default_model().map(str::to_string));
        let effort = fit_effort(
            kind,
            model.as_deref(),
            effort.or_else(|| descriptor.default_effort().map(str::to_string)),
            custom.as_deref(),
        );
        Self {
            target,
            kind,
            custom,
            model,
            effort,
            preset: None,
            pr: None,
            linear: None,
            todo: None,
            under: None,
            mode: AgentMode::Edit,
            automation: None,
        }
    }

    /// The same launch, standing on the modal `under` (or on none). What
    /// every picker's return trip does to the launch it rebuilt, so the box
    /// comes back over the modal it was opened over.
    pub fn with_under(mut self, under: Option<ModalUnder>) -> Self {
        self.under = under;
        self
    }

    /// The same launch, for the pull request `pr` (or for none). What
    /// every picker's return trip does to the launch it rebuilt, so the
    /// PR survives a `Tab` or `^X` pick.
    pub fn with_pr(mut self, pr: Option<PrLaunch>) -> Self {
        self.pr = pr;
        self
    }

    /// The same launch, for the LINEAR issues `linear` (or for none). What
    /// every picker's return trip does to the launch it rebuilt, so the
    /// batch survives a `Tab` or `^X` pick as the PR does.
    pub fn with_linear(mut self, linear: Option<crate::linear::LinearBatch>) -> Self {
        self.linear = linear;
        self
    }

    /// The same launch, for the TODO `todo` (or for none). What every
    /// picker's return trip does to the launch it rebuilt, so the todo
    /// survives a `Tab` or `^X` pick as the PR does.
    pub fn with_todo(mut self, todo: Option<crate::todos::TodoRef>) -> Self {
        self.todo = todo;
        self
    }

    /// The modes this launch can start in, in the order Cycle mode steps
    /// them: edit, then whichever of plan and ask the harness has. Edit
    /// alone — and no `mode` field in the header — for a harness with
    /// neither.
    pub fn modes(&self, cfg: &Config) -> Vec<AgentMode> {
        cfg.effective_harness(self.kind, self.custom.as_deref())
            .mode
            .offered()
    }

    /// The same launch on harness `kind` / `custom` at that harness's own
    /// model and effort — what picking a harness for it makes of it: an
    /// AGENT PRESET that FOLLOWS THE BOX goes along with its pinned model
    /// and effort, one that pins its own harness is dropped, and the pull
    /// request, the Linear issues, the todo, the mode and the modal under
    /// it stay.
    pub fn on_harness(&self, kind: AgentKind, custom: Option<String>, cfg: &Config) -> Self {
        let mut launch = Self::of_kind(self.target.clone(), kind, custom, None, None, cfg);
        if let Some(preset) = self.preset.as_ref().filter(|p| p.follows_box()) {
            launch = launch.pinned_to(preset.model.as_deref(), preset.effort.as_deref(), cfg);
            launch.preset = self.preset.clone();
        }
        launch
            .with_pr(self.pr.clone())
            .with_linear(self.linear.clone())
            .with_todo(self.todo.clone())
            .with_mode(self.mode, cfg)
            .with_under(self.under.clone())
    }

    /// The same launch, in `mode` where its harness has it and in edit
    /// where it does not. What every picker's return trip does to the
    /// launch it rebuilt, so a plan box stays one across a model, effort
    /// or harness pick that can still plan.
    pub fn with_mode(mut self, mode: AgentMode, cfg: &Config) -> Self {
        self.mode = if self.modes(cfg).contains(&mode) {
            mode
        } else {
            AgentMode::Edit
        };
        self
    }

    /// The launch an AGENT PRESET describes, its text kept for the
    /// compose. A preset that FOLLOWS THE BOX
    /// ([`AgentPreset::follows_box`]) keeps the account and harness of
    /// `on` — the box it is picked in — or, with no box up, the `⌘N`
    /// default's, and its model and effort with them, taking only the
    /// MODEL / EFFORT it pins that the harness offers. One that pins a
    /// harness launches that, at its pinned MODEL / EFFORT where it has
    /// them and that harness's defaults where it does not.
    pub fn of_preset(
        target: QuickTarget,
        preset: AgentPreset,
        on: Option<&QuickLaunch>,
        cfg: &Config,
    ) -> Self {
        let mut launch = if preset.follows_box() {
            let base = match on {
                Some(on) => Self::of_kind(
                    target,
                    on.kind,
                    on.custom.clone(),
                    on.model.clone(),
                    on.effort.clone(),
                    cfg,
                ),
                None => Self::from_config(target, cfg),
            };
            base.pinned_to(preset.model.as_deref(), preset.effort.as_deref(), cfg)
        } else {
            Self::of_kind(
                target,
                preset.kind,
                preset.custom_harness.clone(),
                preset.model.clone(),
                preset.effort.clone(),
                cfg,
            )
        };
        launch.preset = Some(Box::new(preset));
        launch
    }

    /// The same launch at `model` and `effort` where its harness offers
    /// them, each left as it was where it does not; the effort fitted to
    /// the model, as every launch surface does.
    pub(crate) fn pinned_to(
        mut self,
        model: Option<&str>,
        effort: Option<&str>,
        cfg: &Config,
    ) -> Self {
        let descriptor = cfg.effective_harness(self.kind, self.custom.as_deref());
        if let Some(model) =
            model.filter(|m| crate::config::fits(m, &crate::config::model_choices_in(&descriptor)))
        {
            self.model = Some(model.to_string());
        }
        let efforts = crate::config::effort_choices_in(&descriptor, self.model.as_deref());
        if let Some(effort) = effort.filter(|e| crate::config::fits(e, &efforts)) {
            self.effort = Some(effort.to_string());
        }
        self.effort = crate::config::fit_effort_in(&descriptor, self.model.as_deref(), self.effort);
        self
    }

    /// The checkout this launch is addressed to, to rewrite when a
    /// stand-in becomes the real row: None for a launch that cuts its
    /// own (`QuickTarget::NewWorktree`).
    pub fn worktree_mut(&mut self) -> Option<&mut WorktreeId> {
        match &mut self.target {
            QuickTarget::Worktree(worktree) => Some(worktree),
            QuickTarget::NewWorktree { .. } => None,
        }
    }

    /// The STARTING PROMPT this launch sends for `task`: the text itself,
    /// or the preset's text with the task at its `{task}`. A LINEAR box's task always
    /// carries its issues: sent empty it is the batch's task (the Linear
    /// Ticket text, `linear::ticket_task`), and typed text gets the issues written out in full
    /// under it — typing never drops them.
    pub fn compose(&self, task: &str) -> String {
        let task = match &self.linear {
            Some(batch) if task.trim().is_empty() => batch.task.clone(),
            Some(batch) => format!(
                "{}\n\n{LINEAR_ISSUES_HEADING}\n\n{}",
                task.trim_end(),
                crate::linear::issue_sections(&batch.issues)
            ),
            None => task.to_string(),
        };
        match &self.preset {
            Some(preset) => preset.compose(&task),
            None => task,
        }
    }

    /// The box with its preset's text written into `text` rather than
    /// wrapped round it unseen at Enter: the box shows what will be sent,
    /// and every word is the user's to edit. The launch keeps the preset
    /// for its name and harness, its text emptied so [`Self::compose`]
    /// never wraps twice. `replacing` is the preset the box was on before,
    /// as saved: its text, where the box still starts or ends with it,
    /// comes off first, so a swap never stacks two. The text comes back in
    /// two halves, the caret's place between them — where the preset's
    /// `{task}` is ([`AgentPreset::halves`]): what goes before it and the
    /// task, then what follows — typing goes where the task does.
    pub fn inline_preset(
        mut self,
        text: &str,
        replacing: Option<&AgentPreset>,
    ) -> (Self, String, String) {
        let mut task = text.trim();
        if let Some(old) = replacing {
            let (before, after) = old.halves();
            let (before, after) = (before.trim(), after.trim());
            if !before.is_empty() {
                task = task.strip_prefix(before).unwrap_or(task).trim_start();
            }
            if !after.is_empty() {
                task = task.strip_suffix(after).unwrap_or(task).trim_end();
            }
        }
        let Some(preset) = self.preset.as_mut() else {
            return (self, text.to_string(), String::new());
        };
        let (before, after) = preset.halves();
        let head = format!("{before}{task}");
        preset.text.clear();
        (self, head, after)
    }

    /// The dialog's title: the pull request or the Linear issues (when the
    /// box is for them), the preset (when one is applied), the worktree Enter will cut first (when it
    /// is a new one) and the flags it will actually launch with, so Enter
    /// is never a surprise —
    /// `Quick prompt · reviewer (claude · opus · high)`,
    /// `Quick prompt · new worktree yellow-fox-jumps (claude)`,
    /// `Quick prompt · PR #42 · reviewer (claude · opus)`.
    pub fn title(&self) -> String {
        let harness = harness_name(self.kind, self.custom.as_deref());
        let opts: Vec<&str> = std::iter::once(harness.as_str())
            .chain((self.mode != AgentMode::Edit).then(|| self.mode.as_str()))
            .chain(self.model.as_deref())
            .chain(self.effort.as_deref())
            .collect();
        let mut head = vec!["Quick prompt".to_string()];
        if let Some(pr) = &self.pr {
            head.push(format!("PR #{}", pr.number));
        }
        if let Some(linear) = &self.linear {
            head.push(linear.title());
        }
        if let Some(preset) = &self.preset {
            head.push(preset.name.clone());
        }
        if let QuickTarget::NewWorktree { branch, .. } = &self.target {
            head.push(format!("{} {branch}", self.new_worktree_label()));
        }
        format!("{} ({})", head.join(" · "), opts.join(" · "))
    }

    /// The line under the title: what Enter will send.
    pub fn label(&self) -> String {
        let linear = self.linear.is_some();
        match (&self.preset, &self.pr) {
            (Some(preset), _) => {
                let sends = if preset.has_text() {
                    "its text with your task"
                } else {
                    "sent as the first prompt"
                };
                let empty = match (linear, preset.has_text()) {
                    (true, _) => "fix the issues",
                    (false, true) => "its text alone",
                    (false, false) => "start with no prompt",
                };
                let issues = if linear {
                    ", the Linear issues added"
                } else {
                    ""
                };
                format!("{} — {sends}{issues} (empty = {empty})", preset.name)
            }
            (None, Some(pr)) => format!(
                "what should the agent do about PR #{}? (empty = start with no prompt)",
                pr.number
            ),
            (None, None) if linear => {
                "what should the agent do? the Linear issues are added below it (empty = fix them together)"
                    .into()
            }
            (None, None) => "what should the agent do? (empty = start with no prompt)".into(),
        }
    }

    /// Are two launches aimed at the same place — the same checkout, or a
    /// fresh one in the same PROJECT, for the same pull request, the same
    /// Linear issues and the same todo? The branch a fresh worktree gets is minted when the box
    /// opens, so two boxes aimed at a new checkout in one project are aimed
    /// alike however their names differ. What a parked [`QuickDraft`] is
    /// matched on: the same aim is the same box reopened, so the whole of
    /// it comes back.
    pub fn aimed_like(&self, other: &Self) -> bool {
        let same_place = match (&self.target, &other.target) {
            (QuickTarget::Worktree(a), QuickTarget::Worktree(b)) => a == b,
            (
                QuickTarget::NewWorktree { project: a, .. },
                QuickTarget::NewWorktree { project: b, .. },
            ) => a == b,
            _ => false,
        };
        same_place
            && self.pr == other.pr
            && self.linear == other.linear
            && self.todo_item() == other.todo_item()
    }

    /// The TODO this launch is for, by list and item.
    pub fn todo_item(&self) -> Option<(&std::path::Path, u64)> {
        self.todo.as_ref().map(|t| (t.repo_path.as_path(), t.item))
    }

    /// Does Enter cut a fresh worktree before it launches? The box's frame
    /// turns green and its header reads `new worktree <branch>` while so,
    /// whether the target came from the WORKTREES PANEL or from the
    /// WORKTREE PICKER's first row.
    pub fn is_new_worktree(&self) -> bool {
        matches!(self.target, QuickTarget::NewWorktree { .. })
    }

    /// What the header calls the fresh worktree this launch makes: a
    /// `checkout` of a branch that already exists, or a `new worktree` cut
    /// for the launch.
    pub fn new_worktree_label(&self) -> &'static str {
        match self.target {
            QuickTarget::NewWorktree { existing: true, .. } => "checkout",
            _ => "new worktree",
        }
    }
}

/// The hotkey: open the task box for the selected WORKTREE. Unlike the
/// AGENT PRESETS list this does not ask for FOCUS on the SESSIONS PANEL —
/// the point of a quick prompt is that it works from wherever you are —
/// but it still needs a checkout to run in, so a PROJECT with no worktree
/// selected opens nothing.
///
/// The one exception is the WORKTREES PANEL — and everywhere, with the
/// QUICK PROMPT NEW WORKTREE SETTING on: `p` there means "a fresh
/// worktree, then this task in it", whatever checkout the cursor is
/// parked on (the root, another checkout) — the checkout does not exist
/// yet, so only the PROJECT has to be selected. Its branch is the same
/// random name the `n` prompt would have offered.
///
/// A cursor parked on an OPEN PRS row — in that panel or, the row still
/// selected, from any other — makes the box a PR SESSION's, the one `e`
/// there hands back less the preset (`open_for_pr`): Enter sends a
/// `CreatePrAgent`, and the fresh worktree is the pull request's own,
/// on its head branch, its stand-in row up under the pull request from
/// the moment Enter is pressed. It used to be the random-branch checkout
/// above, launched with no PR context at all: the session had to check
/// the pull request out by hand, and its row only moved under the pull
/// request once the DAEMON's reconcile noticed the branch — the "slow
/// nesting" that was really a launch aimed at the wrong place.
pub(crate) fn open_quick_prompt(app: &mut App) {
    if app.selected_worktree_pr().is_some() {
        open_for_pr(app);
        return;
    }
    // The WORKTREES PANEL: a fresh worktree of the selected project.
    if app.focus == Focus::Worktrees {
        let Some(project) = app.selected_project().map(|p| p.id.clone()) else {
            return;
        };
        let branch = crate::branch_name::random_name(&app.project_branches(&project));
        open_for(
            app,
            QuickTarget::NewWorktree {
                project,
                branch,
                existing: false,
            },
        );
        return;
    }
    let Some(worktree) = app.selected_worktree().map(|w| w.id.clone()) else {
        return;
    };
    // The stand-in a previous `p` put up: git is still cutting it, and
    // the box would only be refused at Enter.
    if app.is_placeholder_worktree(&worktree) {
        return;
    }
    open_for(app, QuickTarget::Worktree(worktree));
}

/// Open the box for a known target, resolving the launch options now so
/// the title can name what Enter is about to start.
pub(crate) fn open_for(app: &mut App, target: QuickTarget) {
    let launch = QuickLaunch::from_config(target, &Config::load());
    open_box(app, launch);
}

/// `p` with the Worktrees cursor on an OPEN PRS row: the box for a PR
/// SESSION on that pull request, titled for it (`Quick prompt · PR #42`),
/// its header naming the PR's head branch. Enter sends one
/// `CreatePrAgent` — the typed text its STARTING PROMPT — and, when the
/// PROJECT has no checkout on the head branch yet, puts the stand-in rows
/// up at once, nested under the pull request where the DAEMON's real row
/// will list (`create_agent`, through `placeholder::stage`). Nothing to
/// open when the project has no ROOT WORKTREE to address it to.
fn open_for_pr(app: &mut App) {
    if let Some(launch) = pr_launch(app) {
        open_pr_box(app, launch);
    }
}

/// Put up the box for a PR SESSION `launch` — the PROJECT OPEN PRS GROUP
/// row's `p` and the PULL REQUESTS MODAL's `Enter` alike — starting from
/// the text of a launch on the same pull request the DAEMON refused while
/// another modal was up, when there is one.
pub(crate) fn open_pr_box(app: &mut App, launch: QuickLaunch) {
    // The text of a launch the DAEMON refused while another modal was up
    // (`App::parked_pr_prompt`): this box is where it was headed.
    let url = launch.pr.as_ref().map(|pr| pr.url.clone());
    let parked = match app.parked_pr_prompt.take() {
        Some((for_url, text)) if Some(&for_url) == url.as_ref() => Some(text),
        other => {
            app.parked_pr_prompt = other;
            None
        }
    };
    match parked {
        Some(text) => reopen(app, launch, &text),
        None => open_box(app, launch),
    }
}

/// The launch every PR SESSION box starts from — `p`'s and `e`'s alike:
/// the `quick_prompt_kind` SETTING's harness, the pull request under the
/// Worktrees cursor carried as `QuickLaunch::pr`, and the PROJECT's ROOT
/// WORKTREE as the target, which only names the project the create is
/// addressed to (as the `n` picker's does) — the DAEMON picks the
/// checkout, the PR head branch's own. None off a pull request row, and
/// when the project has no root to address it to.
fn pr_launch(app: &App) -> Option<QuickLaunch> {
    let pr = app.selected_worktree_pr().cloned()?;
    let project = app.selected_project()?.id.clone();
    pr_launch_for(app, &project, &pr)
}

/// The PR SESSION launch for `pr` on `project` — what [`pr_launch`] builds
/// for the Worktrees cursor's row, for any open pull request: the PULL
/// REQUESTS MODAL's rows launch through it too. None when the project
/// has no ROOT WORKTREE to address the create to.
pub(crate) fn pr_launch_for(app: &App, project: &ProjectId, pr: &OpenPr) -> Option<QuickLaunch> {
    let root = app.root_worktree(project)?;
    Some(
        QuickLaunch::from_config(QuickTarget::Worktree(root), &Config::load())
            .with_pr(Some(PrLaunch::of(pr))),
    )
}

/// The checkout a picker opened from the box is built against — the
/// `KindPicker` and the `AgentPresetsView` each carry one. For a WORKTREE
/// that does not exist yet it is the PROJECT's ROOT WORKTREE, which every
/// project has whether the panel shows it or not: in quick mode neither
/// picker launches into it, they hand the pick back and the launch keeps
/// its own `target`. None only if the project vanished meanwhile.
pub(crate) fn picker_context(app: &App, launch: &QuickLaunch) -> Option<WorktreeId> {
    match &launch.target {
        QuickTarget::Worktree(id) => Some(id.clone()),
        QuickTarget::NewWorktree { project, .. } => app.root_worktree(project),
    }
}

/// Put the box back after one of its pickers — on a pick, with the new
/// launch, and on Esc with the one it left with. The text is restored
/// either way; that is the whole point of the round trip.
pub(crate) fn reopen(app: &mut App, launch: QuickLaunch, text: &str) {
    reopen_around(app, launch, text, "");
}

/// [`reopen`] with the caret between `head` and `tail` rather than at the
/// end: a preset just written in (`QuickLaunch::inline_preset`) puts it
/// where the task goes, above the text after it.
pub(crate) fn reopen_around(app: &mut App, launch: QuickLaunch, head: &str, tail: &str) {
    // A picker may have re-aimed the box: its draft follows it.
    crate::saved_draft::followed(app, &launch.target, &format!("{head}{tail}"));
    crate::event_loop::open_prompt(app, PromptKind::QuickPrompt(launch));
    if let Some(crate::app::Overlay::Prompt(prompt)) = &mut app.overlay {
        prompt.input.insert_str(head);
        prompt.input.insert_after_caret(tail);
    }
}

/// The box a picker draws under itself: the launch as it stood with the
/// text that was typed into it, built to be drawn and never opened as an
/// overlay. `^P` layers the PROJECT PICKER over this rather than taking
/// the box off the screen, so the task is still in front of you while you
/// pick where it lands; [`reopen`] is what actually hands the box back.
pub(crate) fn backdrop_box(back: &QuickReturn) -> PromptDialog {
    let launch = back.launch.clone();
    PromptDialog::new(
        launch.title(),
        launch.label(),
        back.text.clone(),
        PromptKind::QuickPrompt(launch),
    )
}

/// The branch the box's header names: the selected checkout's, or the
/// one Enter will cut. None only if the selected worktree vanished while
/// the box was up.
pub(crate) fn target_branch(app: &App, launch: &QuickLaunch) -> Option<String> {
    match &launch.target {
        QuickTarget::Worktree(id) => app
            .tree
            .worktrees
            .iter()
            .find(|w| &w.id == id)
            .map(|w| w.branch.clone()),
        QuickTarget::NewWorktree { branch, .. } => Some(branch.clone()),
    }
}

/// `Tab` in the box: which harness this one launch uses. The same AGENT
/// KIND rows the NEW AGENT PICKER offers — so `→` drills into the same
/// MODEL / EFFORT submenus with the same TYPE-AHEAD — but the pick comes
/// back here instead of creating a session, and it clears any AGENT PRESET
/// (a launch spec has one source).
pub(crate) fn open_launch_picker(app: &mut App, back: QuickReturn) {
    if next_account_in_place(app, &back.launch) {
        return;
    }
    let Some(context) = picker_context(app, &back.launch) else {
        return;
    };
    crate::agent_picker::open_kind_picker(
        app,
        crate::agent_picker::KindPicker::quick_prompt(context, back),
    );
}

/// `Tab` in the box with nothing on but Claude accounts: the next account,
/// in the box as it stands — the text, the caret and all — rather than a
/// picker of nothing but accounts. False, with nothing changed, when any
/// other harness is on: the picker opens as ever.
fn next_account_in_place(app: &mut App, launch: &QuickLaunch) -> bool {
    let cfg = Config::load();
    let Some(accounts) = claude_accounts_only(&cfg) else {
        return false;
    };
    let at = accounts
        .iter()
        .position(|(kind, custom)| *kind == launch.kind && *custom == launch.custom)
        .map_or(0, |i| i + 1);
    let (kind, custom) = accounts[at % accounts.len()].clone();
    let next = launch.on_harness(kind, custom, &cfg);
    let Some(Overlay::Prompt(prompt)) = &mut app.overlay else {
        return false;
    };
    prompt.title = next.title();
    prompt.label = next.label();
    prompt.kind = PromptKind::QuickPrompt(next);
    app.dirty = true;
    true
}

/// `⌘U` / `^X` in the box: the saved AGENT PRESETS as a picker — Enter
/// adopts the row's harness, MODEL / EFFORT and text for this launch and
/// Esc comes back unchanged. It only picks: presets are made and changed
/// in Settings → Presets.
pub(crate) fn open_preset_picker(app: &mut App, back: QuickReturn) {
    let presets = crate::agent_presets::load();
    let selected = back
        .launch
        .preset
        .as_ref()
        .and_then(|p| presets.iter().position(|row| row.name == p.name))
        .unwrap_or(0);
    let Some(context) = picker_context(app, &back.launch) else {
        return;
    };
    let mut view = crate::preset_overlays::AgentPresetsView::new(context, presets);
    view.selected = selected;
    view.quick = Some(back);
    app.overlay = Some(Overlay::AgentPresets(view));
}

/// `⌘U` in a LOCKED PANE: the saved AGENT PRESETS as a picker over the
/// agent in the pane, so a preset reaches a session already running without
/// a trip through a new box and the clipboard. The pane stays locked under
/// the list, so the pick and Esc both land back at the agent's prompt.
/// False, with nothing opened, for a pane with no agent's prompt to fill:
/// a shell, a stand-in, a session that has exited.
pub(crate) fn open_preset_picker_for_pane(app: &mut App) -> bool {
    let Some(id) = app.pane_prompt_agent() else {
        return false;
    };
    let Some(agent) = app.tree.agents.iter().find(|agent| &agent.id == id) else {
        return false;
    };
    let (session, worktree) = (SessionRef::Agent(id.clone()), agent.worktree_id.clone());
    let launch = QuickLaunch::from_config(QuickTarget::Worktree(worktree), &Config::load());
    open_preset_picker(
        app,
        QuickReturn {
            into_pane: Some(session),
            ..QuickReturn::fresh(launch)
        },
    );
    true
}

/// The palette's **Agent presets** on a pull request: the saved AGENT PRESETS as a
/// picker for a PR SESSION on that pull request. The pick hands the
/// QUICK PROMPT box back with the preset applied and the PR carried
/// (`QuickLaunch::pr`) — or, for a `skip`-task preset, launches at once
/// — and Enter sends a `CreatePrAgent`: the DAEMON runs it in the
/// PROJECT's checkout of the PR's head branch, reusing one already there
/// and cutting one otherwise, with the PR URL and its work rule in the
/// system prompt and the preset's composed text as the first prompt. The
/// box's target is the PROJECT's ROOT WORKTREE, which only names the
/// PROJECT the create is addressed to (as the `n` picker's is). No box
/// was up when the list opened, so Esc closes it rather than putting up
/// an empty prompt nobody asked for.
pub(crate) fn open_preset_picker_for_pr(app: &mut App) {
    let Some(launch) = pr_launch(app) else {
        return;
    };
    open_preset_picker(app, QuickReturn::fresh(launch));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HarnessField;

    fn worktree() -> QuickTarget {
        QuickTarget::Worktree(WorktreeId::from("wt-1".to_string()))
    }

    fn new_worktree(branch: &str) -> QuickTarget {
        QuickTarget::NewWorktree {
            project: ProjectId::from("p-1".to_string()),
            branch: branch.into(),
            existing: false,
        }
    }

    fn preset(name: &str, kind: AgentKind) -> AgentPreset {
        AgentPreset {
            name: name.into(),
            kind,
            custom_harness: None,
            follow_box: Some(false),
            model: None,
            effort: None,
            text: String::new(),
            skip_task: false,
            system: None,
        }
    }

    #[test]
    fn the_setting_picks_the_harness_and_its_own_model_and_effort() {
        let mut cfg = Config {
            quick_prompt_kind: "codex".into(),
            ..Config::default()
        };
        cfg.set_default("codex", HarnessField::Model, "gpt-5.1-codex");
        cfg.set_default("codex", HarnessField::Effort, "high");
        cfg.set_default("claude", HarnessField::Model, "opus");
        let launch = QuickLaunch::from_config(worktree(), &cfg);
        assert_eq!(launch.kind, AgentKind::Codex);
        assert_eq!(launch.model.as_deref(), Some("gpt-5.1-codex"));
        assert_eq!(launch.effort.as_deref(), Some("high"));
        assert!(launch.preset.is_none());
    }

    #[test]
    fn default_model_and_effort_pass_no_flags() {
        let launch = QuickLaunch::from_config(worktree(), &Config::default());
        assert_eq!(
            (launch.kind, launch.model, launch.effort),
            (AgentKind::Claude, None, None)
        );
    }

    /// A harness switched off in Settings after it was chosen would
    /// otherwise launch a kind the NEW AGENT PICKER no longer offers.
    #[test]
    fn a_disabled_harness_steps_on_to_an_enabled_one() {
        let cfg = Config {
            quick_prompt_kind: "claude".into(),
            claude_enabled: false,
            ..Config::default()
        };
        assert_eq!(
            QuickLaunch::from_config(worktree(), &cfg).kind,
            AgentKind::Codex
        );
    }

    /// A `Tab` pick names only the harness; the rest still comes from that
    /// kind's defaults in Settings, and a drilled-into submenu wins.
    #[test]
    fn a_picked_harness_fills_the_rest_from_its_own_defaults() {
        let mut cfg = Config::default();
        cfg.set_default("codex", HarnessField::Model, "gpt-5.5");
        cfg.set_default("codex", HarnessField::Effort, "high");
        let launch = QuickLaunch::of_kind(worktree(), AgentKind::Codex, None, None, None, &cfg);
        assert_eq!(launch.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(launch.effort.as_deref(), Some("high"));
        let launch = QuickLaunch::of_kind(
            worktree(),
            AgentKind::Codex,
            None,
            Some("gpt-5.1-codex".into()),
            Some("low".into()),
            &cfg,
        );
        assert_eq!(launch.model.as_deref(), Some("gpt-5.1-codex"));
        assert_eq!(launch.effort.as_deref(), Some("low"));
    }

    /// FOLLOW THE BOX: a preset that follows, picked in a box on another
    /// Claude account, keeps that account and the box's model, taking the
    /// effort it pins; with no box up it starts where `⌘N` does. One that
    /// pins a harness moves the box onto it.
    #[test]
    fn a_following_preset_keeps_the_boxs_account() {
        let mut cfg = Config::default();
        cfg.claude_accounts
            .push(orion_core::claude_account::ClaudeAccount {
                id: "claude-work".into(),
                config_dir: "~/.claude-work".into(),
                name: String::new(),
                enabled: true,
            });
        cfg.quick_prompt_kind = "claude-work".into();
        let on_work = QuickLaunch::of_kind(
            worktree(),
            AgentKind::Claude,
            Some("claude-work".into()),
            Some("sonnet".into()),
            None,
            &cfg,
        );
        let follows = AgentPreset {
            follow_box: Some(true),
            effort: Some("high".into()),
            ..preset("ticket", AgentKind::Claude)
        };
        let launch = QuickLaunch::of_preset(worktree(), follows.clone(), Some(&on_work), &cfg);
        assert_eq!(
            (launch.kind, launch.custom.as_deref()),
            (AgentKind::Claude, Some("claude-work"))
        );
        assert_eq!(launch.model.as_deref(), Some("sonnet"), "the box's model");
        assert_eq!(
            launch.effort.as_deref(),
            Some("high"),
            "the preset's effort"
        );
        let fresh = QuickLaunch::of_preset(worktree(), follows.clone(), None, &cfg);
        assert_eq!(
            fresh.custom.as_deref(),
            Some("claude-work"),
            "where ⌘N starts"
        );
        // On a box with no effort to take, a pinned one it lacks is dropped.
        let on_opencode =
            QuickLaunch::of_kind(worktree(), AgentKind::OpenCode, None, None, None, &cfg);
        let launch = QuickLaunch::of_preset(worktree(), follows, Some(&on_opencode), &cfg);
        assert_eq!((launch.kind, launch.effort), (AgentKind::OpenCode, None));

        let pinned = preset("codex", AgentKind::Codex);
        let launch = QuickLaunch::of_preset(worktree(), pinned, Some(&on_work), &cfg);
        assert_eq!((launch.kind, launch.custom), (AgentKind::Codex, None));
    }

    /// A preset pins what it names and inherits the rest, exactly as an
    /// AGENT PRESET launch from the SESSIONS PANEL does.
    #[test]
    fn a_preset_pins_what_it_names_and_wraps_the_task() {
        let mut cfg = Config::default();
        cfg.set_default("claude", HarnessField::Effort, "high");
        let reviewer = AgentPreset {
            model: Some("opus".into()),
            text: "Be strict.\n\n{task}\n\nRun the tests.".into(),
            ..preset("reviewer", AgentKind::Claude)
        };
        let launch = QuickLaunch::of_preset(worktree(), reviewer, None, &cfg);
        assert_eq!(launch.kind, AgentKind::Claude);
        assert_eq!(launch.model.as_deref(), Some("opus"));
        assert_eq!(
            launch.effort.as_deref(),
            Some("high"),
            "an unpinned effort falls back to the default in Settings"
        );
        assert_eq!(
            launch.compose("Fix auth"),
            "Be strict.\n\nFix auth\n\nRun the tests."
        );
    }

    /// A LINEAR box sent empty sends its batch's task; typed text gets the
    /// issues in full under it — a section each, its description whole —
    /// and a preset wraps the whole of it.
    #[test]
    fn a_linear_box_always_carries_its_issues() {
        let batch = crate::linear::LinearBatch {
            issues: vec![
                crate::linear::tests::issue("ENG-1", "ENG-1", "Login"),
                crate::linear::LinearIssue {
                    description: "It hangs.".into(),
                    ..crate::linear::tests::issue("ENG-2", "ENG-2", "Logout")
                },
            ],
            task: "the template".into(),
        };
        let cfg = Config::default();
        let launch = QuickLaunch::from_config(worktree(), &cfg).with_linear(Some(batch));
        assert_eq!(launch.compose(""), "the template");
        assert_eq!(launch.compose("  "), "the template");
        let typed = "go\n\nThe Linear issues, in full — everything you need is here, no Linear access required:\n\n\
                     ### ENG-1: Login\nIn Progress · https://linear.app/x/issue/ENG-1\n\n(no description)\n\n\
                     ### ENG-2: Logout\nIn Progress · https://linear.app/x/issue/ENG-2\n\nIt hangs.";
        assert_eq!(launch.compose("go"), typed);
        let wrapped = QuickLaunch::of_preset(
            worktree(),
            AgentPreset {
                text: "Plan first.".into(),
                ..preset("linear", AgentKind::Claude)
            },
            None,
            &cfg,
        )
        .with_linear(launch.linear.clone());
        assert_eq!(wrapped.compose("go"), format!("Plan first.\n\n{typed}"));
        assert_eq!(wrapped.compose(""), "Plan first.\n\nthe template");
    }

    /// A parked DRAFT comes back whole only into the box it left: the
    /// same checkout and pull request. The branch a fresh worktree
    /// would get is minted per box, so it never decides the match.
    #[test]
    fn a_draft_matches_the_box_it_was_typed_in() {
        let cfg = Config::default();
        let here = QuickLaunch::from_config(worktree(), &cfg);
        assert!(here.aimed_like(&QuickLaunch::of_preset(
            worktree(),
            preset("reviewer", AgentKind::Codex),
            None,
            &cfg
        )));
        assert!(!here.aimed_like(&QuickLaunch::from_config(
            QuickTarget::Worktree(WorktreeId::from("wt-2".to_string())),
            &cfg
        )));
        assert!(!here.aimed_like(&QuickLaunch::from_config(new_worktree("a"), &cfg)));

        // Two boxes aimed at a fresh checkout in one project are the same
        // box, however the random branch came out.
        let fresh = QuickLaunch::from_config(new_worktree("blue-fox-runs"), &cfg);
        assert!(fresh.aimed_like(&QuickLaunch::from_config(
            new_worktree("red-owl-digs"),
            &cfg
        )));

        // The pull request is part of the aim: a box for one is not the
        // box for none.
        let for_pr = here.clone().with_pr(Some(PrLaunch {
            url: "https://github.com/o/r/pull/42".into(),
            head: "feat".into(),
            number: 42,
        }));
        assert!(!for_pr.aimed_like(&here));
    }

    #[test]
    fn the_title_and_label_name_the_launch() {
        let cfg = Config::default();
        let plain = QuickLaunch::of_kind(
            worktree(),
            AgentKind::Claude,
            None,
            Some("opus".into()),
            Some("high".into()),
            &cfg,
        );
        assert_eq!(plain.title(), "Quick prompt (claude · opus · high)");
        assert_eq!(
            plain.label(),
            "what should the agent do? (empty = start with no prompt)"
        );
        assert_eq!(plain.compose("do it"), "do it", "no preset, no wrapping");

        let wrapped = QuickLaunch::of_preset(
            worktree(),
            AgentPreset {
                text: "Be strict.".into(),
                ..preset("reviewer", AgentKind::Cursor)
            },
            None,
            &cfg,
        );
        assert_eq!(wrapped.title(), "Quick prompt · reviewer (cursor)");
        assert_eq!(
            wrapped.label(),
            "reviewer — its text with your task (empty = its text alone)"
        );

        let bare =
            QuickLaunch::of_preset(worktree(), preset("scratch", AgentKind::Cursor), None, &cfg);
        assert_eq!(
            bare.label(),
            "scratch — sent as the first prompt (empty = start with no prompt)"
        );
    }

    /// A PR SESSION's box names the pull request, keeps it through a
    /// preset, and offers no task when sent empty: the PR rides the
    /// system prompt, the preset's text is the task.
    #[test]
    fn a_pr_launch_names_the_pull_request_and_keeps_it_through_a_preset() {
        let cfg = Config::default();
        let pr = PrLaunch {
            url: "https://github.com/o/r/pull/42".into(),
            head: "fix-login".into(),
            number: 42,
        };
        let plain = QuickLaunch::of_kind(worktree(), AgentKind::Claude, None, None, None, &cfg)
            .with_pr(Some(pr.clone()));
        assert_eq!(plain.title(), "Quick prompt · PR #42 (claude)");
        assert_eq!(
            plain.label(),
            "what should the agent do about PR #42? (empty = start with no prompt)"
        );
        assert!(!plain.is_new_worktree());

        let wrapped = QuickLaunch::of_preset(
            worktree(),
            AgentPreset {
                text: "Be strict.".into(),
                ..preset("reviewer", AgentKind::Cursor)
            },
            None,
            &cfg,
        )
        .with_pr(Some(pr.clone()));
        assert_eq!(wrapped.pr.as_ref(), Some(&pr));
        assert_eq!(wrapped.title(), "Quick prompt · PR #42 · reviewer (cursor)");
        assert_eq!(
            wrapped.label(),
            "reviewer — its text with your task (empty = its text alone)"
        );
        assert_eq!(wrapped.compose("fix it"), "Be strict.\n\nfix it");
    }

    /// A launch into a worktree that does not exist yet says so — and
    /// names the branch Enter is about to cut — before the flags.
    #[test]
    fn the_title_names_the_worktree_a_launch_will_cut_first() {
        let cfg = Config::default();
        let fresh = QuickLaunch::of_kind(
            new_worktree("yellow-fox-jumps"),
            AgentKind::Claude,
            None,
            Some("opus".into()),
            None,
            &cfg,
        );
        assert_eq!(
            fresh.title(),
            "Quick prompt · new worktree yellow-fox-jumps (claude · opus)"
        );
        assert_eq!(
            fresh.label(),
            "what should the agent do? (empty = start with no prompt)"
        );

        let wrapped = QuickLaunch::of_preset(
            new_worktree("yellow-fox-jumps"),
            preset("reviewer", AgentKind::Cursor),
            None,
            &cfg,
        );
        assert_eq!(
            wrapped.title(),
            "Quick prompt · reviewer · new worktree yellow-fox-jumps (cursor)"
        );
    }

    /// A preset picked onto a box is written into its text, the caret's
    /// place between the task and the text after it, and never wrapped again at Enter;
    /// swapping presets takes the old one's text out first.
    #[test]
    fn a_preset_is_written_into_the_box_and_swaps_cleanly() {
        let cfg = Config::default();
        let strict = AgentPreset {
            text: "Be strict.\n\n{task}\n\nRun the tests.".into(),
            ..preset("reviewer", AgentKind::Claude)
        };
        let (launch, head, tail) = QuickLaunch::of_preset(worktree(), strict.clone(), None, &cfg)
            .inline_preset("Fix auth", None);
        assert_eq!(head, "Be strict.\n\nFix auth");
        assert_eq!(tail, "\n\nRun the tests.");
        assert_eq!(launch.compose("as typed"), "as typed", "no second wrapping");
        assert_eq!(
            launch.preset.as_ref().map(|p| p.name.as_str()),
            Some("reviewer")
        );

        let planner = AgentPreset {
            text: "Plan first.".into(),
            ..preset("planner", AgentKind::Claude)
        };
        let (_, head, tail) = QuickLaunch::of_preset(worktree(), planner.clone(), None, &cfg)
            .inline_preset(&format!("{head}{tail}"), Some(&strict));
        assert_eq!(
            (head.as_str(), tail.as_str()),
            ("Plan first.\n\nFix auth", "")
        );

        let (_, head, _) =
            QuickLaunch::of_preset(worktree(), planner, None, &cfg).inline_preset("", None);
        assert_eq!(head, "Plan first.\n\n", "a blank line to type the task on");
    }

    /// An empty box with no preset starts the CLI with no first prompt —
    /// the session `n` would start, on the harness and model the title
    /// names. The label says so.
    #[test]
    fn an_empty_box_starts_the_cli_with_no_first_prompt() {
        let cfg = Config::default();
        let plain = QuickLaunch::of_kind(worktree(), AgentKind::Claude, None, None, None, &cfg);
        assert_eq!(plain.title(), "Quick prompt (claude)");
        assert_eq!(
            plain.label(),
            "what should the agent do? (empty = start with no prompt)"
        );
        assert_eq!(plain.compose(""), "", "and sends it no first prompt");
    }
}
