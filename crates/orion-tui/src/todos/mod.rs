//! PROJECT TODOS (`⌘I`): a project's own todo list, kept on this machine
//! only (`store`), in groups that fold, each item with Linear's priority.
//! Groups go two levels deep: a top-level group, and the groups in it.
//! The order is the list's own: `⌥↑`/`⌥↓` walk an item anywhere in it —
//! into a nested group and back out — a nested group past what is beside
//! it, or a top-level group past the next, and a priority set puts an
//! item (or a nested group, every item in it set the same) at the end of
//! its level's run. `⌥→` groups items — one alone becomes a group of its
//! name — and `⌥←` takes them out again. Ticking an item strikes it through
//! where it stands while the modal is up; once it goes, so does the item
//! — kept in the file for the DONE panel (`done`) beside the lists, what
//! was ticked today, this week, month or quarter. A nested group with
//! everything in it ticked is complete, and goes the same way; a top-level
//! one stays, empty, for what is added to it next. The modal itself is
//! `view`.
//!
//! Days are local, never UTC: a tick at 11pm is that day's. "Today" is
//! read off the clock at every draw ([`today`]), so the list rolls over
//! by itself after midnight with no day stored anywhere.

pub mod done;
pub mod store;
pub mod view;

use chrono::{DateTime, Local, NaiveDate};

pub use store::{Group, Item, TodoFile};
pub(crate) use view::{draw, handle_key, handle_mouse, open, paste, reopen, TodoView};

/// The time now, local — or the one a test set ([`with_now`]).
pub fn now() -> DateTime<Local> {
    #[cfg(test)]
    if let Some(at) = NOW.with(|n| *n.borrow()) {
        return at;
    }
    Local::now()
}

/// Today's local date: what "done today" and an item's age count from.
pub fn today() -> NaiveDate {
    now().date_naive()
}

#[cfg(test)]
thread_local! {
    static NOW: std::cell::RefCell<Option<DateTime<Local>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with the clock stopped at `at`.
#[cfg(test)]
pub fn with_now<T>(at: DateTime<Local>, f: impl FnOnce() -> T) -> T {
    NOW.with(|slot| {
        let prev = slot.replace(Some(at));
        let out = f();
        slot.replace(prev);
        out
    })
}

/// The todo an agent launch was sent at: which list, which item — and
/// the others selected with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoRef {
    pub repo_path: std::path::PathBuf,
    pub item: u64,
    pub also: Vec<u64>,
}

/// The DAEMON made the session a launch from the TODOS MODAL asked for:
/// each item it was sent at remembers it — its chip, and `Enter`'s way
/// back to it — and the worktree it works in, whose pull request merging
/// ticks the item.
pub(crate) fn agent_started(app: &mut crate::app::App, todo: TodoRef, agent: &orion_core::AgentId) {
    let worktree = app
        .tree
        .agents
        .iter()
        .find(|a| &a.id == agent)
        .map(|a| a.worktree_id.0.clone());
    let Some(file) = app.todos.get_mut(&todo.repo_path) else {
        return;
    };
    let mut changed = false;
    for id in std::iter::once(todo.item).chain(todo.also) {
        if let Some(item) = file.item_mut(id) {
            item.agent = Some(agent.0.clone());
            item.worktree.clone_from(&worktree);
            changed = true;
        }
    }
    if changed {
        store::save(file);
        app.dirty = true;
    }
}

/// The todo the session `agent` was sent at, in whichever list holds it:
/// what the session's row on the grid names after its prompt.
pub(crate) fn of_agent<'a>(
    app: &'a crate::app::App,
    agent: &orion_core::AgentId,
) -> Option<&'a Item> {
    // An open one first: a launch at several items puts its agent on each.
    app.todos
        .values()
        .flat_map(|file| &file.items)
        .filter(|item| item.agent.as_deref() == Some(agent.0.as_str()))
        .min_by_key(|item| item.done.is_some())
}

/// An item's box: `☑` ticked, `☐` open.
pub(crate) fn mark(item: &Item) -> &'static str {
    if item.done.is_some() {
        "☑"
    } else {
        "☐"
    }
}

/// `worktree`'s pull request was just seen to merge: every open todo an
/// agent was sent at there is ticked — held in sight where it stands, as
/// a tick by hand is, on a TODOS MODAL up on its list — and the footer
/// says so. The item's own worktree finds it, and for one kept from
/// before that was, the agent on it.
pub(crate) fn merge_landed(app: &mut crate::app::App, worktree: &orion_core::WorktreeId) {
    let agents: Vec<String> = app
        .tree
        .agents
        .iter()
        .filter(|a| &a.worktree_id == worktree)
        .map(|a| a.id.0.clone())
        .collect();
    view::load_every_list(app);
    let on_it = |item: &Item| match &item.worktree {
        Some(w) => *w == worktree.0,
        None => item.agent.as_ref().is_some_and(|a| agents.contains(a)),
    };
    let now = now();
    let open_dir = view::view(app).map(|v| v.dir.clone());
    let (mut count, mut first, mut held) = (0, None, Vec::new());
    for (dir, file) in &mut app.todos {
        let before = count;
        for item in file.items.iter_mut() {
            if item.done.is_some() || item.agent.is_none() || !on_it(item) {
                continue;
            }
            item.done = Some(now);
            count += 1;
            first.get_or_insert_with(|| item.text.clone());
            if open_dir.as_ref() == Some(dir) {
                held.push(item.id);
            }
        }
        if count > before {
            store::save(file);
        }
    }
    let words = match (count, first) {
        (1, Some(text)) => format!("done: {text} — its pull request merged"),
        (0, _) | (_, None) => return,
        (n, _) => format!("{n} todos done — their pull request merged"),
    };
    view::hold(app, &held);
    app.flash = Some(crate::flash::Flash::done(words));
    app.dirty = true;
}

/// How deep groups nest: a top-level group and the groups in it. The
/// walks stop there, so a hand-edited file with a group under itself
/// cannot hang the draw ([`TodoFile::lift_deep_groups`] brings a deeper
/// one up).
const MAX_DEPTH: usize = 2;

impl Item {
    /// The local day it was ticked, if it was.
    pub fn done_on(&self) -> Option<NaiveDate> {
        self.done.map(|at| at.date_naive())
    }

    /// Ticked on `today`.
    pub fn done_today(&self, today: NaiveDate) -> bool {
        self.done_on() == Some(today)
    }

    /// In the list: open, or ticked while the modal has been up (`held`)
    /// — struck through at the bottom of its group until the modal goes.
    pub fn shown(&self, held: &[u64]) -> bool {
        self.done.is_none() || held.contains(&self.id)
    }

    /// Whole days an open item has carried over: 0 for one written today.
    pub fn age(&self, today: NaiveDate) -> i64 {
        (today - self.created).num_days().max(0)
    }
}

/// A row of a group's contents: one of its items, or a group under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Child {
    Item(u64),
    Group(u64),
}

/// Where in a group's open contents a moved item lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum At {
    Start,
    End,
    Before(Child),
    After(Child),
}

/// What a group `⌥→` makes is called until it is named.
pub const NEW_GROUP: &str = "New group";

/// The top-level group an item with no group to go in goes into.
pub const INBOX: &str = "Inbox";

/// How long a ticked item stays in the file for the DONE page and the
/// week in review ([`TodoFile::prune_done`]).
pub const DONE_KEEP_DAYS: u64 = 120;

/// How many priorities there are: Linear's four and none.
pub const PRIORITIES: usize = crate::linear::PRIORITY_ORDER.len();

/// What a group header totals, nested groups included: the open items at
/// each priority — by [`crate::linear::priority_rank`], urgent first —
/// and the ones ticked today.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub open: [usize; PRIORITIES],
    pub done_today: usize,
}

impl Counts {
    pub fn open_total(&self) -> usize {
        self.open.iter().sum()
    }
}

impl TodoFile {
    /// A file from before [`store::VERSION`] 2, its items put in the order
    /// they were drawn in then: by priority, urgent first, each priority
    /// in the order they stood. True when it was one — the load writes it
    /// back, so this runs once a file.
    pub fn upgrade(&mut self) -> bool {
        if self.version >= 2 {
            return false;
        }
        // Stable: equal priorities keep the order they stand in.
        self.items
            .sort_by_key(|i| crate::linear::priority_rank(i.priority));
        self.version = store::VERSION;
        true
    }

    /// Items ticked more than [`DONE_KEEP_DAYS`] before `today` gone from
    /// the file — and a nested group with nothing left in it after that,
    /// which would otherwise stand empty where it was complete. A
    /// top-level group stays. True when any went.
    pub fn prune_done(&mut self, today: NaiveDate) -> bool {
        let Some(cutoff) = today.checked_sub_days(chrono::Days::new(DONE_KEEP_DAYS)) else {
            return false;
        };
        let stale: std::collections::HashSet<u64> = self
            .items
            .iter()
            .filter(|i| i.done_on().is_some_and(|day| day < cutoff))
            .map(|i| i.id)
            .collect();
        if stale.is_empty() {
            return false;
        }
        let emptied: Vec<u64> = self
            .groups
            .iter()
            .filter(|g| g.parent.is_some())
            .map(|g| g.id)
            .filter(|g| {
                let mut items = self.subtree_items(*g).peekable();
                items.peek().is_some() && items.all(|i| stale.contains(&i.id))
            })
            .collect();
        for id in stale {
            self.delete_item(id);
        }
        self.groups.retain(|g| !emptied.contains(&g.id));
        true
    }

    /// An id no group or item has — or ever had: the counter only goes
    /// up, and starts past every id in a file written before it was kept.
    pub fn take_id(&mut self) -> u64 {
        let groups = self.groups.iter().map(|g| g.id);
        let items = self.items.iter().map(|i| i.id);
        let past = groups.chain(items).max().map_or(1, |id| id + 1);
        let id = self.next_id.max(past);
        self.next_id = id + 1;
        id
    }

    pub fn group(&self, id: u64) -> Option<&Group> {
        self.groups.iter().find(|g| g.id == id)
    }

    pub fn group_mut(&mut self, id: u64) -> Option<&mut Group> {
        self.groups.iter_mut().find(|g| g.id == id)
    }

    pub fn item(&self, id: u64) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn item_mut(&mut self, id: u64) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    /// The groups directly under `parent` (`None`: the top), in order.
    pub fn subgroups(&self, parent: Option<u64>) -> impl Iterator<Item = &Group> {
        self.groups.iter().filter(move |g| g.parent == parent)
    }

    /// The group `group` is nested in, if it is.
    pub fn parent_of(&self, group: u64) -> Option<u64> {
        self.group(group)?.parent
    }

    /// Every item in `group` and the groups under it.
    fn subtree_items(&self, group: u64) -> impl Iterator<Item = &Item> {
        let groups = self.subtree(group);
        self.items.iter().filter(move |i| groups.contains(&i.group))
    }

    /// Everything in it ticked: a nested group with items, every one of
    /// them done. It leaves the list once its ticks are no longer held. A
    /// top-level group never is: it stays, empty, until it is deleted.
    pub fn complete(&self, group: u64) -> bool {
        if self.parent_of(group).is_none() {
            return false;
        }
        let mut items = self.subtree_items(group).peekable();
        items.peek().is_some() && items.all(|i| i.done.is_some())
    }

    /// In the list: open, or complete with a tick in it from while the
    /// modal has been up (`held`).
    fn group_shown(&self, group: u64, held: &[u64]) -> bool {
        !self.complete(group) || self.subtree_items(group).any(|i| held.contains(&i.id))
    }

    /// `group`'s open contents in the order drawn: its open items as they
    /// stand, and each nested group not complete right before the item it
    /// names (`Group::before`) — or the next open one after it — else
    /// after them all.
    pub fn open_children(&self, group: u64) -> Vec<Child> {
        self.children(group, &[])
    }

    /// `group`'s contents as drawn: [`TodoFile::open_children`], with what
    /// was ticked while the modal has been up (`held`) — an item, or a
    /// nested group it completed — kept where it stood.
    pub fn children(&self, group: u64, held: &[u64]) -> Vec<Child> {
        let subs: Vec<&Group> = self
            .subgroups(Some(group))
            .filter(|g| self.group_shown(g.id, held))
            .collect();
        let mut placed = vec![false; subs.len()];
        let mut out = Vec::new();
        let mut waiting = Vec::new();
        for item in self.items.iter().filter(|i| i.group == group) {
            for (k, sub) in subs.iter().enumerate() {
                if !placed[k] && sub.before == Some(item.id) {
                    placed[k] = true;
                    waiting.push(Child::Group(sub.id));
                }
            }
            if item.done.is_none() || held.contains(&item.id) {
                out.append(&mut waiting);
                out.push(Child::Item(item.id));
            }
        }
        out.append(&mut waiting);
        let rest = subs.iter().zip(&placed).filter(|(_, placed)| !**placed);
        out.extend(rest.map(|(g, _)| Child::Group(g.id)));
        out
    }

    /// The top-level groups, in the order they stand — the ones with
    /// nothing open in them too.
    pub fn top_groups(&self) -> Vec<u64> {
        self.subgroups(None).map(|g| g.id).collect()
    }

    /// `group`'s own items as drawn, its nested groups left out.
    pub fn shown_items(&self, group: u64, held: &[u64]) -> Vec<&Item> {
        self.children(group, held)
            .into_iter()
            .filter_map(|c| match c {
                Child::Item(id) => self.item(id),
                Child::Group(_) => None,
            })
            .collect()
    }

    /// A group's open contents put in the order `seq` has them: its items
    /// into the places in [`TodoFile::items`] they held between them, its
    /// groups likewise in [`TodoFile::groups`], each standing before the
    /// item after it in `seq`.
    fn arrange(&mut self, seq: &[Child]) {
        let items: Vec<u64> = seq
            .iter()
            .filter_map(|c| match c {
                Child::Item(id) => Some(*id),
                Child::Group(_) => None,
            })
            .collect();
        let mut slots: Vec<usize> = items.iter().filter_map(|id| self.index_of(*id)).collect();
        slots.sort_unstable();
        let moved: Vec<Item> = items
            .iter()
            .filter_map(|id| self.item(*id).cloned())
            .collect();
        if moved.len() == slots.len() {
            for (slot, item) in slots.into_iter().zip(moved) {
                self.items[slot] = item;
            }
        }
        let groups: Vec<u64> = seq
            .iter()
            .filter_map(|c| match c {
                Child::Group(id) => Some(*id),
                Child::Item(_) => None,
            })
            .collect();
        let mut slots: Vec<usize> = groups
            .iter()
            .filter_map(|id| self.groups.iter().position(|g| g.id == *id))
            .collect();
        slots.sort_unstable();
        let moved: Vec<Group> = groups
            .iter()
            .filter_map(|id| self.group(*id).cloned())
            .collect();
        if moved.len() == slots.len() {
            for (slot, group) in slots.into_iter().zip(moved) {
                self.groups[slot] = group;
            }
        }
        for (k, child) in seq.iter().enumerate() {
            let Child::Group(id) = child else {
                continue;
            };
            let before = seq[k + 1..].iter().find_map(|c| match c {
                Child::Item(id) => Some(*id),
                Child::Group(_) => None,
            });
            if let Some(group) = self.group_mut(*id) {
                group.before = before;
            }
        }
    }

    /// `group`'s header counts, every group under it added in.
    pub fn counts(&self, group: u64, today: NaiveDate) -> Counts {
        let mut counts = Counts::default();
        self.add_counts(group, today, &mut counts, 0);
        counts
    }

    fn add_counts(&self, group: u64, today: NaiveDate, counts: &mut Counts, depth: usize) {
        if depth >= MAX_DEPTH {
            return;
        }
        for item in self.items.iter().filter(|i| i.group == group) {
            if item.done.is_none() {
                counts.open[crate::linear::priority_rank(item.priority).min(PRIORITIES - 1)] += 1;
            } else if item.done_today(today) {
                counts.done_today += 1;
            }
        }
        for sub in self.subgroups(Some(group)) {
            self.add_counts(sub.id, today, counts, depth + 1);
        }
    }

    /// Every open item, the count on the project's tab.
    pub fn open_count(&self) -> usize {
        self.items.iter().filter(|i| i.done.is_none()).count()
    }

    /// The names from the top down to `group`: `["MCP fixes", "storyline
    /// prompt"]`.
    pub fn path(&self, group: u64) -> Vec<&str> {
        let mut names: Vec<&str> = self
            .ancestors(group)
            .into_iter()
            .filter_map(|g| self.group(g).map(|g| g.name.as_str()))
            .collect();
        names.reverse();
        names
    }

    /// `group` and every group it is in, innermost first.
    pub fn ancestors(&self, group: u64) -> Vec<u64> {
        let mut out = Vec::new();
        let mut at = self.group(group);
        while let Some(g) = at {
            if out.len() >= MAX_DEPTH {
                break;
            }
            out.push(g.id);
            at = g.parent.and_then(|p| self.group(p));
        }
        out
    }

    /// `group` unfolded, and every group it is in: what lands in it is
    /// in sight.
    pub fn reveal(&mut self, group: u64) {
        for id in self.ancestors(group) {
            if let Some(g) = self.group_mut(id) {
                g.collapsed = false;
            }
        }
    }

    /// `group` while it is still there, else the [`TodoFile::inbox`].
    pub fn group_or_inbox(&mut self, group: Option<u64>) -> u64 {
        match group.filter(|g| self.group(*g).is_some()) {
            Some(group) => group,
            None => self.inbox(),
        }
    }

    /// Where `group`'s first item stands in [`TodoFile::items`] — the end
    /// when it has none.
    fn group_start(&self, group: u64) -> usize {
        self.items
            .iter()
            .position(|i| i.group == group)
            .unwrap_or(self.items.len())
    }

    /// [`TodoFile::path`] as a line reads it: `MCP fixes › storyline prompt`.
    pub fn path_label(&self, group: u64) -> String {
        self.path(group).join(" › ")
    }

    /// `group` and every group under it, outermost first.
    pub fn subtree(&self, group: u64) -> Vec<u64> {
        let mut out = vec![group];
        let mut i = 0;
        while i < out.len() && out.len() <= self.groups.len() {
            let id = out[i];
            out.extend(self.subgroups(Some(id)).map(|g| g.id));
            i += 1;
        }
        out
    }

    /// How many items `group` holds, nested ones and ticked ones included:
    /// what deleting it would take with it.
    pub fn size(&self, group: u64) -> usize {
        self.subtree_items(group).count()
    }

    /// Where `item` stands in [`TodoFile::items`].
    fn index_of(&self, item: u64) -> Option<usize> {
        self.items.iter().position(|i| i.id == item)
    }

    /// A new open item right after `after`, in its group.
    pub fn insert_after(&mut self, after: u64, text: &str, today: NaiveDate) -> Option<u64> {
        let group = self.item(after)?.group;
        let id = self.add_item(group, text, today);
        let item = self.items.pop()?;
        let at = self.index_of(after).map_or(self.items.len(), |i| i + 1);
        self.items.insert(at, item);
        Some(id)
    }

    /// `items` put into `group`: right after `after`, else before the
    /// group's first item, in their order — each as it was, its priority
    /// and all.
    pub fn place(&mut self, items: Vec<Item>, group: u64, after: Option<u64>) {
        let at = match after.and_then(|a| self.index_of(a)) {
            Some(i) => i + 1,
            None => self.group_start(group),
        };
        for (n, mut item) in items.into_iter().enumerate() {
            item.group = group;
            self.items.insert(at + n, item);
        }
    }

    /// `⌥↑`/`⌥↓`: `ids` — in the order drawn — each a place up or down
    /// the list as drawn: past the item beside it; into a nested group it
    /// meets, at the near end, and off a nested group's far end out into
    /// the group around it, right past it; off a top-level group's end,
    /// onto the start of the next one (or the end of the one before).
    /// Nothing moves when the one leading the way has nowhere to go. The
    /// groups they went into.
    pub fn move_items(&mut self, ids: &[u64], up: bool) -> Option<Vec<u64>> {
        let order: Vec<u64> = if up {
            ids.to_vec()
        } else {
            ids.iter().rev().copied().collect()
        };
        let lead = *order.first()?;
        // The lead's step, worked out once: the guard and its own move.
        let mut first = Some(self.step_target(Child::Item(lead), up)?);
        let mut entered = Vec::new();
        for id in order {
            let Some((group, at)) = first
                .take()
                .or_else(|| self.step_target(Child::Item(id), up))
            else {
                continue;
            };
            self.put(Child::Item(id), group, at);
            entered.push(group);
        }
        Some(entered)
    }

    /// `⌥↑`/`⌥↓` on a group's header: the group a place up or down the
    /// list as drawn. A nested one goes as an item does — past the item or
    /// group beside it, never into one (groups nest one deep), off its
    /// group's end onto the start of the next top-level group (or the end
    /// of the one before), and no further than the last one's end (or the
    /// first's start). A top-level one goes past the top-level group
    /// beside it. False when it has nowhere to go.
    pub fn move_group(&mut self, group: u64, up: bool) -> bool {
        if self.parent_of(group).is_none() {
            return self.move_top_group(group, up);
        }
        let me = Child::Group(group);
        let Some((to, at)) = self.step_target(me, up) else {
            return false;
        };
        self.put(me, to, at);
        true
    }

    /// A top-level `group` past the top-level group beside it.
    fn move_top_group(&mut self, group: u64, up: bool) -> bool {
        let tops = self.top_groups();
        let Some(here) = tops.iter().position(|g| *g == group) else {
            return false;
        };
        let beside = if up {
            here.checked_sub(1)
        } else {
            Some(here + 1)
        };
        let Some(other) = beside.and_then(|i| tops.get(i)).copied() else {
            return false;
        };
        self.stand_beside(group, other, !up);
        true
    }

    /// `group` moved in [`TodoFile::groups`] to right after `other` — or,
    /// not `after`, right before it: where a top-level group stands among
    /// the others.
    fn stand_beside(&mut self, group: u64, other: u64, after: bool) {
        let Some(from) = self.groups.iter().position(|g| g.id == group) else {
            return;
        };
        let moved = self.groups.remove(from);
        let at = self
            .groups
            .iter()
            .position(|g| g.id == other)
            .map_or(self.groups.len(), |i| i + usize::from(after));
        self.groups.insert(at, moved);
    }

    /// Where one step up or down takes `child` — an open item, or a nested
    /// group not complete — if anywhere.
    fn step_target(&self, child: Child, up: bool) -> Option<(u64, At)> {
        let group = match child {
            Child::Item(id) => self.item(id).filter(|i| i.done.is_none())?.group,
            Child::Group(id) => self.parent_of(id)?,
        };
        let kids = self.open_children(group);
        let at = kids.iter().position(|c| *c == child)?;
        let beside = if up { at.checked_sub(1) } else { Some(at + 1) };
        match beside.and_then(|i| kids.get(i)).copied() {
            // An item goes into a nested group it meets; a group past it.
            Some(Child::Group(sub)) if matches!(child, Child::Item(_)) => {
                Some((sub, if up { At::End } else { At::Start }))
            }
            Some(other) => Some((
                group,
                if up {
                    At::Before(other)
                } else {
                    At::After(other)
                },
            )),
            None => match self.parent_of(group) {
                Some(parent) => {
                    let me = Child::Group(group);
                    Some((parent, if up { At::Before(me) } else { At::After(me) }))
                }
                None => {
                    let tops = self.top_groups();
                    let here = tops.iter().position(|g| *g == group)?;
                    let next = if up {
                        here.checked_sub(1)
                    } else {
                        Some(here + 1)
                    };
                    let next = *next.and_then(|i| tops.get(i))?;
                    Some((next, if up { At::End } else { At::Start }))
                }
            },
        }
    }

    /// `child` — an open item, or a nested group — into `group`'s open
    /// contents `at`, the group it left keeping the rest of its own in
    /// order.
    fn put(&mut self, child: Child, group: u64, at: At) {
        let from = match child {
            Child::Item(id) => self.item(id).map(|i| i.group),
            Child::Group(id) => self.parent_of(id),
        };
        let Some(from) = from else {
            return;
        };
        // Both worked out before it goes: the group it leaves stands in
        // the one around it even when this was the last open thing in it.
        let mut seq: Vec<Child> = self
            .open_children(group)
            .into_iter()
            .filter(|c| *c != child)
            .collect();
        let left: Vec<Child> = self
            .open_children(from)
            .into_iter()
            .filter(|c| *c != child)
            .collect();
        let index = match at {
            At::Start => 0,
            At::End => seq.len(),
            At::Before(c) => seq.iter().position(|x| *x == c).unwrap_or(seq.len()),
            At::After(c) => seq
                .iter()
                .position(|x| *x == c)
                .map_or(seq.len(), |i| i + 1),
        };
        seq.insert(index, child);
        if from != group {
            match child {
                Child::Item(id) => {
                    if let Some(it) = self.item_mut(id) {
                        it.group = group;
                    }
                }
                Child::Group(id) => {
                    if let Some(g) = self.group_mut(id) {
                        g.parent = Some(group);
                    }
                }
            }
            self.arrange(&left);
        }
        self.arrange(&seq);
    }

    /// The group every one of `ids` is in, when they are all open and in
    /// the same one.
    pub fn shared_group(&self, ids: &[u64]) -> Option<u64> {
        let mut groups = ids
            .iter()
            .map(|id| self.item(*id).filter(|i| i.done.is_none()).map(|i| i.group));
        let first = groups.next()??;
        groups.all(|g| g == Some(first)).then_some(first)
    }

    /// `⌥←` on every item of a nested group: it goes, what was in it
    /// standing in its place in the group around it. False when it is not
    /// nested.
    pub fn ungroup(&mut self, group: u64) -> bool {
        let Some(parent) = self.parent_of(group) else {
            return false;
        };
        let mut seq = self.open_children(parent);
        let inner = self.open_children(group);
        match seq.iter().position(|c| *c == Child::Group(group)) {
            Some(at) => {
                seq.splice(at..=at, inner);
            }
            None => seq.extend(inner),
        }
        for item in self.items.iter_mut().filter(|i| i.group == group) {
            item.group = parent;
        }
        for sub in self.groups.iter_mut().filter(|g| g.parent == Some(group)) {
            sub.parent = Some(parent);
        }
        self.groups.retain(|g| g.id != group);
        self.arrange(&seq);
        true
    }

    /// `⌥←` on open items in a nested group: out of it into the group
    /// around it, in their order, right after it — the group gone when
    /// that leaves nothing open in it. False when they are not all in one
    /// nested group.
    pub fn outdent(&mut self, ids: &[u64]) -> bool {
        let Some(group) = self.shared_group(ids) else {
            return false;
        };
        let Some(parent) = self.parent_of(group) else {
            return false;
        };
        let mine = |c: &Child| matches!(c, Child::Item(id) if ids.contains(id));
        let kids = self.open_children(group);
        let (moving, left): (Vec<Child>, Vec<Child>) = kids.into_iter().partition(mine);
        if left.is_empty() {
            return self.ungroup(group);
        }
        let mut seq = self.open_children(parent);
        let at = seq
            .iter()
            .position(|c| *c == Child::Group(group))
            .map_or(seq.len(), |i| i + 1);
        seq.splice(at..at, moving);
        for id in ids {
            if let Some(item) = self.item_mut(*id) {
                item.group = parent;
            }
        }
        self.arrange(&left);
        self.arrange(&seq);
        true
    }

    /// `⌥→`: `ids`, open items in one top-level group, into a new group in
    /// it named [`NEW_GROUP`], standing where the first of them stood.
    /// None when they are not — groups nest one deep.
    pub fn group_items(&mut self, ids: &[u64]) -> Option<u64> {
        let group = self.shared_group(ids)?;
        if self.parent_of(group).is_some() {
            return None;
        }
        let mine = |c: &Child| matches!(c, Child::Item(id) if ids.contains(id));
        let kids = self.open_children(group);
        let at = kids.iter().position(mine)?;
        let (inner, mut seq): (Vec<Child>, Vec<Child>) = kids.into_iter().partition(mine);
        let new = self.add_group(Some(group), NEW_GROUP);
        seq.insert(at, Child::Group(new));
        for id in ids {
            if let Some(item) = self.item_mut(*id) {
                item.group = new;
            }
        }
        self.arrange(&seq);
        self.arrange(&inner);
        Some(new)
    }

    /// `⌥→` on one open item of a top-level group: the item made a nested
    /// group, named for it and at its priority, standing where it stood —
    /// or, tied to an agent, the item kept as the first thing in it, so the
    /// tie is too. None when it is not in a top-level group — groups nest
    /// one deep.
    pub fn item_to_group(&mut self, item: u64) -> Option<u64> {
        let group = self.shared_group(&[item])?;
        if self.parent_of(group).is_some() {
            return None;
        }
        let me = self.item(item)?.clone();
        if me.agent.is_some() {
            let new = self.group_items(&[item])?;
            if let Some(g) = self.group_mut(new) {
                g.name = me.text;
            }
            return Some(new);
        }
        let mut seq = self.open_children(group);
        let new = self.add_group(Some(group), &me.text);
        if let Some(g) = self.group_mut(new) {
            g.priority = me.priority;
        }
        for child in &mut seq {
            if *child == Child::Item(item) {
                *child = Child::Group(new);
            }
        }
        self.delete_item(item);
        self.arrange(&seq);
        Some(new)
    }

    /// `⌥→` on one open item of a top-level group right under a nested
    /// group: into that group, at its end — nothing moves on screen. The
    /// group it went into; None when there is no group right above it.
    pub fn join_group_above(&mut self, item: u64) -> Option<u64> {
        let group = self.shared_group(&[item])?;
        if self.parent_of(group).is_some() {
            return None;
        }
        let kids = self.open_children(group);
        let at = kids.iter().position(|c| *c == Child::Item(item))?;
        let Child::Group(sub) = *kids.get(at.checked_sub(1)?)? else {
            return None;
        };
        self.put(Child::Item(item), sub, At::End);
        Some(sub)
    }

    /// `⌥←` on a nested group's header: it a top-level group of its own,
    /// its items with it, standing right after the one it was in — what
    /// else was in that one stays there. False when it is not nested.
    pub fn group_to_section(&mut self, group: u64) -> bool {
        let Some(parent) = self.parent_of(group) else {
            return false;
        };
        let left: Vec<Child> = self
            .open_children(parent)
            .into_iter()
            .filter(|c| *c != Child::Group(group))
            .collect();
        if let Some(g) = self.group_mut(group) {
            g.parent = None;
            g.before = None;
            g.priority = 0;
        }
        self.arrange(&left);
        self.stand_beside(group, parent, true);
        true
    }

    /// The top-level group right before `group`, if any.
    fn top_group_before(&self, group: u64) -> Option<u64> {
        let tops = self.top_groups();
        let here = tops.iter().position(|g| *g == group)?;
        tops.get(here.checked_sub(1)?).copied()
    }

    /// `⌥→` on a top-level group's header: into the one above it, at its
    /// end — a nested group with its items in it, or, holding nothing open,
    /// an item named for it, what was ticked in it going along. None when
    /// there is no group above, or it holds groups of its own (groups nest one deep). The nested group, or the
    /// item, it became.
    pub fn section_to_group(&mut self, group: u64) -> Option<Child> {
        if self.parent_of(group).is_some() || self.subgroups(Some(group)).next().is_some() {
            return None;
        }
        let above = self.top_group_before(group)?;
        // A nested group with only ticks in it would be complete, and gone.
        if self.open_children(group).is_empty() {
            let name = self.group(group)?.name.clone();
            let item = self.add_item(above, &name, today());
            for ticked in self.items.iter_mut().filter(|i| i.group == group) {
                ticked.group = above;
            }
            self.groups.retain(|g| g.id != group);
            return Some(Child::Item(item));
        }
        let from = self.groups.iter().position(|g| g.id == group)?;
        let mut moved = self.groups.remove(from);
        moved.parent = Some(above);
        moved.before = None;
        moved.collapsed = false;
        self.groups.push(moved);
        let mut seq: Vec<Child> = self
            .open_children(above)
            .into_iter()
            .filter(|c| *c != Child::Group(group))
            .collect();
        seq.push(Child::Group(group));
        self.arrange(&seq);
        Some(Child::Group(group))
    }

    /// Whether `group` holds groups of its own.
    pub fn has_subgroups(&self, group: u64) -> bool {
        self.subgroups(Some(group)).next().is_some()
    }

    /// `⌘G` on a nested group's header: it an item again, named for it,
    /// where it stood, what was in it loose right under it. The item.
    pub fn group_to_item(&mut self, group: u64) -> Option<u64> {
        let parent = self.parent_of(group)?;
        let me = self.group(group)?.clone();
        let inner = self.open_children(group);
        let mut seq = self.open_children(parent);
        let item = self.add_item(parent, &me.name, today());
        if let Some(i) = self.item_mut(item) {
            i.priority = me.priority;
        }
        let mut with = vec![Child::Item(item)];
        with.extend(inner);
        match seq.iter().position(|c| *c == Child::Group(group)) {
            Some(at) => {
                seq.splice(at..=at, with);
            }
            None => seq.extend(with),
        }
        for i in self.items.iter_mut().filter(|i| i.group == group) {
            i.group = parent;
        }
        self.groups.retain(|g| g.id != group);
        self.arrange(&seq);
        Some(item)
    }

    /// `⌘G` on an item in a nested group: a new nested group named for
    /// it, right after the one it was in, the open items under it going
    /// with it. The group.
    pub fn split_group_at(&mut self, item: u64) -> Option<u64> {
        let group = self.shared_group(&[item])?;
        let parent = self.parent_of(group)?;
        let me = self.item(item)?.clone();
        let kids = self.open_children(group);
        let at = kids.iter().position(|c| *c == Child::Item(item))?;
        let below: Vec<u64> = kids[at + 1..]
            .iter()
            .filter_map(|c| match c {
                Child::Item(id) => Some(*id),
                Child::Group(_) => None,
            })
            .collect();
        let new = self.add_group_after(Some(parent), &me.text, Some(Child::Group(group)));
        if let Some(g) = self.group_mut(new) {
            g.priority = me.priority;
        }
        for id in &below {
            if let Some(i) = self.item_mut(*id) {
                i.group = new;
            }
        }
        let inner: Vec<Child> = below.iter().map(|id| Child::Item(*id)).collect();
        self.arrange(&inner);
        self.delete_item(item);
        Some(new)
    }

    /// `item` at Linear's `level` — and, open and now out of order with
    /// the items either side of it, moved to the end of the run of items
    /// at its level, so a list kept in priority order stays so.
    pub fn set_priority(&mut self, item: u64, level: u8) {
        let Some(me) = self.item_mut(item) else {
            return;
        };
        me.priority = level;
        if me.done.is_some() {
            return;
        }
        let group = me.group;
        self.rerank(group, Child::Item(item), level);
    }

    /// `⌘P` on a nested group: it at Linear's `level`, and every item in
    /// it reset to the same — one set on its own after that keeps its
    /// own until the group's is set again. The group moves as an item
    /// does ([`TodoFile::set_priority`]); set to none, it stays put.
    pub fn set_group_priority(&mut self, group: u64, level: u8) {
        let groups = self.subtree(group);
        for g in self.groups.iter_mut().filter(|g| groups.contains(&g.id)) {
            g.priority = level;
        }
        for item in self.items.iter_mut().filter(|i| groups.contains(&i.group)) {
            item.priority = level;
        }
        if let Some(parent) = self.parent_of(group).filter(|_| level != 0) {
            self.rerank(parent, Child::Group(group), level);
        }
    }

    /// Where `child` ranks among its group's contents: an item by its
    /// priority, a nested group by its own once it has one.
    fn rank(&self, child: &Child) -> Option<usize> {
        match child {
            Child::Item(id) => self
                .item(*id)
                .map(|i| crate::linear::priority_rank(i.priority)),
            Child::Group(id) => self
                .group(*id)
                .filter(|g| g.priority != 0)
                .map(|g| crate::linear::priority_rank(g.priority)),
        }
    }

    /// `child` of `group`, just set to `level` — moved to the end of the
    /// run at its level when it now stands out of order with the ranked
    /// ones either side of it.
    fn rerank(&mut self, group: u64, child: Child, level: u8) {
        let mut seq = self.open_children(group);
        let Some(at) = seq.iter().position(|c| *c == child) else {
            return;
        };
        let mine = crate::linear::priority_rank(level);
        let over = seq[..at].iter().rev().find_map(|c| self.rank(c));
        let under = seq[at + 1..].iter().find_map(|c| self.rank(c));
        if over.is_none_or(|r| r <= mine) && under.is_none_or(|r| mine <= r) {
            return;
        }
        seq.remove(at);
        let to = seq
            .iter()
            .position(|c| self.rank(c).is_some_and(|r| r > mine))
            .or_else(|| {
                seq.iter()
                    .rposition(|c| self.rank(c).is_some())
                    .map(|i| i + 1)
            })
            .unwrap_or(0);
        seq.insert(to, child);
        self.arrange(&seq);
    }

    /// A new group named `name` under `parent`, after its siblings.
    pub fn add_group(&mut self, parent: Option<u64>, name: &str) -> u64 {
        let id = self.take_id();
        self.groups.push(Group {
            id,
            parent,
            name: name.to_string(),
            collapsed: false,
            before: None,
            priority: 0,
        });
        id
    }

    /// [`TodoFile::add_group`], nested: standing right after `after` among
    /// `parent`'s contents when it is there, else after them all.
    pub fn add_group_after(
        &mut self,
        parent: Option<u64>,
        name: &str,
        after: Option<Child>,
    ) -> u64 {
        let id = self.add_group(parent, name);
        match (parent, after) {
            (Some(parent), Some(after)) => self.put(Child::Group(id), parent, At::After(after)),
            // A top-level one right after the top-level group named.
            (None, Some(Child::Group(other))) => self.stand_beside(id, other, true),
            _ => {}
        }
        id
    }

    /// A new open item in `group`, written down `today`.
    pub fn add_item(&mut self, group: u64, text: &str, today: NaiveDate) -> u64 {
        let id = self.take_id();
        self.items.push(Item {
            id,
            group,
            text: text.to_string(),
            priority: 0,
            created: today,
            done: None,
            agent: None,
            worktree: None,
            target: None,
            built_in: None,
            queued: false,
        });
        id
    }

    /// Tick `item` at `now`, or untick it. True when it is now done.
    pub fn toggle(&mut self, item: u64, now: DateTime<Local>) -> bool {
        let Some(item) = self.item_mut(item) else {
            return false;
        };
        item.done = match item.done {
            Some(_) => None,
            None => Some(now),
        };
        item.done.is_some()
    }

    /// `space` on a nested group: every open item in it ticked at `now` —
    /// or, with none open, the ones ticked while the modal has been up
    /// (`held`) open again; one ticked another time stays so. The items
    /// it changed.
    pub fn toggle_group(&mut self, group: u64, now: DateTime<Local>, held: &[u64]) -> Vec<u64> {
        let groups = self.subtree(group);
        let mine = |i: &Item| groups.contains(&i.group);
        let tick = self.items.iter().any(|i| mine(i) && i.done.is_none());
        let mut changed = Vec::new();
        for item in self.items.iter_mut().filter(|i| mine(i)) {
            let flip = if tick {
                item.done.is_none()
            } else {
                held.contains(&item.id)
            };
            if flip {
                item.done = tick.then_some(now);
                changed.push(item.id);
            }
        }
        changed
    }

    /// `item` gone — a nested group that stood before it now before the
    /// next item in its group.
    pub fn delete_item(&mut self, item: u64) {
        let Some(at) = self.index_of(item) else {
            return;
        };
        let group = self.items[at].group;
        let next = self.items[at + 1..]
            .iter()
            .find(|i| i.group == group)
            .map(|i| i.id);
        for g in self.groups.iter_mut().filter(|g| g.before == Some(item)) {
            g.before = next;
        }
        self.items.remove(at);
    }

    /// `group`, every group under it and all their items.
    pub fn delete_group(&mut self, group: u64) {
        let gone = self.subtree(group);
        self.items.retain(|i| !gone.contains(&i.group));
        self.groups.retain(|g| !gone.contains(&g.id));
    }

    /// Every group nested deeper than [`MAX_DEPTH`] — a pasted list could
    /// make one — lifted into the top-level group it is under, after the
    /// groups nested there, its items with it: nothing in it drops out of
    /// sight. True when one moved.
    pub fn lift_deep_groups(&mut self) -> bool {
        let mut lifted = false;
        for i in 0..self.groups.len() {
            // Up to the top, however deep — and no further round a group
            // a hand edit put under itself.
            let mut chain = vec![self.groups[i].id];
            while let Some(parent) = chain.last().and_then(|g| self.parent_of(*g)) {
                if chain.contains(&parent) {
                    break;
                }
                chain.push(parent);
            }
            let top = chain.last().copied();
            if chain.len() > MAX_DEPTH {
                let group = &mut self.groups[i];
                group.parent = top;
                group.before = None;
                lifted = true;
            }
        }
        lifted
    }

    /// The top-level group named [`INBOX`], made when missing: where an
    /// item goes with no group to go in.
    pub fn inbox(&mut self) -> u64 {
        let inbox = self.subgroups(None).find(|g| g.name == INBOX).map(|g| g.id);
        match inbox {
            Some(id) => id,
            None => self.add_group(None, INBOX),
        }
    }
}

/// The Monday `today`'s week starts on.
pub fn monday(today: NaiveDate) -> NaiveDate {
    use chrono::Datelike;
    today - chrono::Days::new(u64::from(today.weekday().num_days_from_monday()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::path::Path;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 10, d).unwrap()
    }

    fn at(d: u32, h: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 10, d, h, 0, 0).unwrap()
    }

    /// What a group holds, as text: items by name, groups in brackets.
    fn shape(file: &TodoFile, group: u64) -> Vec<String> {
        file.open_children(group)
            .into_iter()
            .map(|c| match c {
                Child::Item(id) => file.item(id).unwrap().text.clone(),
                Child::Group(id) => format!("[{}]", file.group(id).unwrap().name),
            })
            .collect()
    }

    #[test]
    fn levels_change_only_the_row_and_what_it_holds() {
        let mut file = TodoFile::new(Path::new("/tmp/x"));
        let mcp = file.add_group(None, "MCP");
        let web = file.add_group(None, "Web");
        let story = file.add_group(Some(mcp), "story");
        file.add_item(story, "s1", day(1));
        let s2 = file.add_item(story, "s2", day(1));
        file.add_item(story, "s3", day(1));
        file.add_item(mcp, "after", day(1));
        file.add_item(web, "w", day(1));
        assert_eq!(shape(&file, mcp), ["after", "[story]"]);

        // ⌘G on s2: a group right after story, s3 going with it.
        let g = file.split_group_at(s2).unwrap();
        assert_eq!(shape(&file, story), ["s1"]);
        assert_eq!(shape(&file, g), ["s3"]);
        assert_eq!(file.parent_of(g), Some(mcp));

        // story a section: right after MCP, only its own points; the rest
        // stay in MCP.
        assert!(file.group_to_section(story));
        let tops: Vec<u64> = file.subgroups(None).map(|g| g.id).collect();
        assert_eq!(tops, [mcp, story, web]);
        assert_eq!(shape(&file, story), ["s1"]);
        assert!(shape(&file, mcp).contains(&"[s2]".to_string()));

        // Back in: a group at the end of MCP.
        assert_eq!(file.section_to_group(story), Some(Child::Group(story)));
        assert_eq!(
            shape(&file, mcp).last().map(String::as_str),
            Some("[story]")
        );
        // A section holding groups won't go in; an empty one goes as a point.
        assert_eq!(file.section_to_group(web).map(|_| ()), Some(()));
        assert!(file.section_to_group(mcp).is_none());
        let empty = file.add_group(None, "Empty");
        assert!(matches!(file.section_to_group(empty), Some(Child::Item(_))));
        assert!(file.group(empty).is_none());

        // A group back to a point, its points loose under it.
        let item = file.group_to_item(g).unwrap();
        let shown = shape(&file, mcp);
        let at = shown.iter().position(|t| t == "s2").unwrap();
        assert_eq!(shown[at + 1], "s3");
        assert_eq!(file.item(item).unwrap().group, mcp);
    }

    fn texts(items: &[&Item]) -> Vec<String> {
        items.iter().map(|i| i.text.clone()).collect()
    }

    /// A group's contents as drawn, by name: items as their text, nested
    /// groups as `[name]`.
    fn drawn(file: &TodoFile, group: u64, held: &[u64]) -> Vec<String> {
        file.children(group, held)
            .into_iter()
            .map(|c| match c {
                Child::Item(id) => file.item(id).unwrap().text.clone(),
                Child::Group(id) => format!("[{}]", file.group(id).unwrap().name),
            })
            .collect()
    }

    /// A file from before the order was kept is put in the order it was
    /// drawn in — by priority, each priority as it stood — once; from
    /// then on the order is the list's own.
    #[test]
    fn an_old_file_is_put_in_priority_order_once() {
        let mut file = TodoFile::new(Path::new("/r"));
        file.version = 1;
        let g = file.add_group(None, "G");
        for (text, priority) in [
            ("none", 0),
            ("low", 4),
            ("urgent", 1),
            ("high", 2),
            ("high2", 2),
        ] {
            let id = file.add_item(g, text, day(6));
            file.item_mut(id).unwrap().priority = priority;
        }
        file.upgrade();
        assert_eq!(file.version, store::VERSION);
        assert_eq!(
            drawn(&file, g, &[]),
            ["urgent", "high", "high2", "low", "none"]
        );
        let none = file.items.last().unwrap().id;
        file.move_items(&[none], true).unwrap();
        file.upgrade();
        assert_eq!(
            drawn(&file, g, &[]),
            ["urgent", "high", "high2", "none", "low"]
        );
    }

    /// An item ticked more than 120 days ago leaves the file; one ticked
    /// since, and every open one, stays. A nested group that held only
    /// those is gone too, rather than standing empty; a top-level one, or
    /// one with anything left in it, stays, and a nested group stands
    /// before the next item when the one it stood before went.
    #[test]
    fn ticks_older_than_120_days_are_pruned() {
        let today = day(30);
        let ago = |days: u64| {
            let d = today - chrono::Days::new(days);
            Local
                .from_local_datetime(&d.and_hms_opt(9, 0, 0).unwrap())
                .unwrap()
        };
        let mut file = TodoFile::new(Path::new("/r"));
        let keep = file.add_group(None, "Keep");
        let stale = file.add_item(keep, "stale", day(1));
        file.item_mut(stale).unwrap().done = Some(ago(121));
        let recent = file.add_item(keep, "recent", day(1));
        file.item_mut(recent).unwrap().done = Some(ago(120));
        let sub = file.add_group(Some(keep), "Sub");
        file.group_mut(sub).unwrap().before = Some(stale);
        file.add_item(sub, "open", day(1));
        let after = file.add_item(keep, "after", day(1));
        let old = file.add_group(None, "Old");
        let gone = file.add_item(old, "gone", day(1));
        file.item_mut(gone).unwrap().done = Some(ago(400));
        let old_sub = file.add_group(Some(old), "Old sub");
        let gone = file.add_item(old_sub, "gone too", day(1));
        file.item_mut(gone).unwrap().done = Some(ago(400));
        let empty = file.add_group(None, "Empty");

        assert!(file.prune_done(today));
        let left: Vec<&str> = file.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(left, ["recent", "open", "after"]);
        assert!(file.group(old_sub).is_none(), "held only pruned ticks");
        assert!(file.group(old).is_some(), "a top-level group stays");
        assert!(file.group(sub).is_some() && file.group(empty).is_some());
        assert_eq!(file.group(sub).unwrap().before, Some(recent));
        assert!(!file.prune_done(today), "nothing more to go");
        let _ = after;
    }

    /// A tick stays where it stood while the modal that ticked it is up
    /// (`held`) — nothing moves under the cursor; after that it is out of
    /// the list.
    #[test]
    fn a_tick_stays_put_while_held_then_goes() {
        let mut file = TodoFile::new(Path::new("/r"));
        let g = file.add_group(None, "G");
        let a = file.add_item(g, "a", day(6));
        let b = file.add_item(g, "b", day(6));
        file.add_item(g, "c", day(6));
        file.toggle(b, at(6, 9));
        file.toggle(a, at(6, 10));
        assert_eq!(drawn(&file, g, &[a, b]), ["a", "b", "c"]);
        assert_eq!(drawn(&file, g, &[]), ["c"]);
        // Unticked, still where it stood.
        file.toggle(a, at(6, 11));
        assert_eq!(drawn(&file, g, &[a, b]), ["a", "b", "c"]);
    }

    /// A nested group with every item in it ticked is complete: where it
    /// stood in the group around it while its ticks are held, then out of
    /// sight. An empty group is not complete, and a top-level one never
    /// is: it stays in the list with nothing in it.
    #[test]
    fn a_complete_group_stays_put_then_goes() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "Top");
        let a = file.add_item(top, "a", day(6));
        let sub = file.add_group(Some(top), "Sub");
        let s1 = file.add_item(sub, "s1", day(6));
        file.add_item(top, "b", day(6));
        let next = file.add_group(None, "Next");
        let empty = file.add_group(None, "Empty");
        assert!(!file.complete(empty));
        assert_eq!(drawn(&file, top, &[]), ["a", "b", "[Sub]"]);
        file.toggle(s1, at(6, 9));
        assert!(file.complete(sub));
        assert_eq!(drawn(&file, top, &[s1]), ["a", "b", "[Sub]"]);
        file.toggle(a, at(6, 8));
        assert_eq!(drawn(&file, top, &[s1, a]), ["a", "b", "[Sub]"]);
        assert_eq!(drawn(&file, top, &[]), ["b"]);
        let b = file.items.iter().find(|i| i.text == "b").unwrap().id;
        file.toggle(b, at(6, 10));
        assert!(!file.complete(top));
        assert_eq!(file.top_groups(), [top, next, empty]);
        assert!(drawn(&file, top, &[]).is_empty());
        file.add_item(top, "later", day(7));
        assert_eq!(drawn(&file, top, &[]), ["later"]);
    }

    /// A top-level group with only ticks in it, put into the one above, is
    /// an item there — not a nested group with everything done, which
    /// would be out of sight — and its ticks are kept.
    #[test]
    fn a_ticked_off_section_goes_into_the_one_above_as_an_item() {
        let mut file = TodoFile::new(Path::new("/r"));
        let a = file.add_group(None, "A");
        let b = file.add_group(None, "Hiring");
        let shipped = file.add_item(b, "shipped", day(5));
        file.toggle(shipped, at(6, 9));
        assert!(matches!(file.section_to_group(b), Some(Child::Item(_))));
        assert_eq!(file.top_groups(), [a]);
        assert_eq!(drawn(&file, a, &[]), ["Hiring"]);
        assert_eq!(file.item(shipped).unwrap().group, a);
    }

    /// A header counts its nested groups' items too: the open ones at
    /// each priority, and the ones ticked today — not those ticked before.
    #[test]
    fn counts_take_in_nested_groups() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "MCP fixes");
        let sub = file.add_group(Some(top), "storyline prompt");
        let a = file.add_item(top, "a", day(1));
        file.item_mut(a).unwrap().priority = 1;
        let b = file.add_item(sub, "b", day(1));
        file.item_mut(b).unwrap().priority = 2;
        file.add_item(sub, "c", day(1));
        let today = file.add_item(sub, "done today", day(1));
        file.toggle(today, at(6, 23));
        let earlier = file.add_item(sub, "done yesterday", day(1));
        file.toggle(earlier, at(5, 12));
        let counts = file.counts(top, day(6));
        assert_eq!(counts.open, [1, 1, 0, 0, 1]);
        assert_eq!(counts.open_total(), 3);
        assert_eq!(counts.done_today, 1);
        assert_eq!(file.counts(sub, day(6)).open_total(), 2);
        assert_eq!(file.path_label(sub), "MCP fixes › storyline prompt");
        assert_eq!(file.item(a).unwrap().age(day(6)), 5);
    }

    /// A group three levels down — or deeper — is lifted into the
    /// top-level group it is under, its items with it; one two levels down
    /// stays where it is, and a group under itself goes nowhere.
    #[test]
    fn a_group_deeper_than_two_levels_is_lifted() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "UI");
        let later = file.add_group(Some(top), "Later");
        let deeper = file.add_group(Some(later), "Much later");
        let deepest = file.add_group(Some(deeper), "Someday");
        file.add_item(deeper, "x", day(6));
        file.add_item(deepest, "y", day(6));
        let looped = file.add_group(None, "Loop");
        file.group_mut(looped).unwrap().parent = Some(looped);
        assert!(file.lift_deep_groups());
        assert_eq!(file.parent_of(later), Some(top));
        assert_eq!(file.parent_of(deeper), Some(top));
        assert_eq!(file.parent_of(deepest), Some(top));
        assert_eq!(file.parent_of(looped), Some(looped));
        assert_eq!(texts(&file.shown_items(deeper, &[])), ["x"]);
        assert_eq!(file.counts(top, day(6)).open_total(), 2);
        assert!(!file.lift_deep_groups(), "once");
    }

    /// The week runs Monday to Sunday: a Sunday's is the Monday before.
    #[test]
    fn the_week_starts_on_monday() {
        // 2026-10-04 is a Sunday, 10-05 a Monday, 10-07 a Wednesday.
        assert_eq!(monday(day(7)), day(5));
        assert_eq!(monday(day(5)), day(5));
        assert_eq!(
            monday(day(4)),
            NaiveDate::from_ymd_opt(2026, 9, 28).unwrap()
        );
    }

    /// A deleted item's id is never handed out again — not even across a
    /// save — and a file from before the counter starts past its ids.
    #[test]
    fn ids_are_never_reused() {
        let mut file = TodoFile::new(Path::new("/r"));
        let g = file.add_group(None, "G");
        let a = file.add_item(g, "a", day(6));
        let b = file.add_item(g, "b", day(6));
        file.delete_item(b);
        let back: TodoFile = serde_json::from_str(&serde_json::to_string(&file).unwrap()).unwrap();
        let mut file = back;
        let c = file.add_item(g, "c", day(6));
        assert!(c > b && c != a, "{a} {b} {c}");
        let mut old = TodoFile::new(Path::new("/r"));
        old.groups.push(Group {
            id: 9,
            parent: None,
            name: "old".into(),
            collapsed: false,
            before: None,
            priority: 0,
        });
        assert_eq!(old.take_id(), 10);
    }

    /// A new item after another is drawn right under it, with no
    /// priority of its own.
    #[test]
    fn an_item_inserted_after_another_is_drawn_under_it() {
        let mut file = TodoFile::new(Path::new("/r"));
        let g = file.add_group(None, "G");
        let a = file.add_item(g, "a", day(6));
        file.add_item(g, "b", day(6));
        file.item_mut(a).unwrap().priority = 2;
        let c = file.insert_after(a, "c", day(6)).unwrap();
        assert_eq!(file.item(c).unwrap().priority, 0);
        assert_eq!(drawn(&file, g, &[]), ["a", "c", "b"]);
        file.insert_after(c, "d", day(6)).unwrap();
        assert_eq!(drawn(&file, g, &[]), ["a", "c", "d", "b"]);
    }

    /// `⌥↓` walks an item down the list as drawn, whatever its priority:
    /// past the items, into a nested group at its top, through it, out
    /// of its bottom right under it, on past the rest of the group, then
    /// onto the start of the next. `⌥↑` walks the same way back.
    #[test]
    fn an_item_moves_through_a_nested_group_and_out() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "A");
        let a1 = file.add_item(top, "a1", day(6));
        let x = file.add_item(top, "x", day(6));
        file.item_mut(x).unwrap().priority = 1;
        let a2 = file.add_item(top, "a2", day(6));
        let a3 = file.add_item(top, "a3", day(6));
        let sub = file.add_group(Some(top), "Sub");
        file.add_item(sub, "s1", day(6));
        file.add_item(sub, "s2", day(6));
        // Sub stands between a2 and a3.
        file.group_mut(sub).unwrap().before = Some(a3);
        let next = file.add_group(None, "B");
        file.add_item(next, "b1", day(6));
        assert_eq!(drawn(&file, top, &[]), ["a1", "x", "a2", "[Sub]", "a3"]);

        let down = |file: &mut TodoFile| file.move_items(&[x], false).unwrap();
        down(&mut file);
        assert_eq!(drawn(&file, top, &[]), ["a1", "a2", "x", "[Sub]", "a3"]);
        assert_eq!(down(&mut file), [sub]);
        assert_eq!(drawn(&file, sub, &[]), ["x", "s1", "s2"]);
        down(&mut file);
        down(&mut file);
        assert_eq!(drawn(&file, sub, &[]), ["s1", "s2", "x"]);
        assert_eq!(down(&mut file), [top]);
        assert_eq!(drawn(&file, top, &[]), ["a1", "a2", "[Sub]", "x", "a3"]);
        assert_eq!(drawn(&file, sub, &[]), ["s1", "s2"]);
        down(&mut file);
        assert_eq!(drawn(&file, top, &[]), ["a1", "a2", "[Sub]", "a3", "x"]);
        assert_eq!(down(&mut file), [next]);
        assert_eq!(drawn(&file, next, &[]), ["x", "b1"]);
        assert_eq!(file.item(x).unwrap().priority, 1, "its priority kept");

        // And back up: onto A's end, then into Sub's bottom.
        let up = |file: &mut TodoFile| file.move_items(&[x], true).unwrap();
        assert_eq!(up(&mut file), [top]);
        up(&mut file);
        assert_eq!(drawn(&file, top, &[]), ["a1", "a2", "[Sub]", "x", "a3"]);
        assert_eq!(up(&mut file), [sub]);
        assert_eq!(drawn(&file, sub, &[]), ["s1", "s2", "x"]);
        up(&mut file);
        up(&mut file);
        up(&mut file);
        assert_eq!(drawn(&file, top, &[]), ["a1", "a2", "x", "[Sub]", "a3"]);
        // The first group's top has nowhere to go: nothing moves.
        assert!(file.move_items(&[a1, a2], true).is_none());
        let _ = a2;
    }

    /// A selection moves as one: down into a nested group and out again,
    /// in its order.
    #[test]
    fn a_selection_moves_together() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "A");
        let a = file.add_item(top, "a", day(6));
        let b = file.add_item(top, "b", day(6));
        let sub = file.add_group(Some(top), "Sub");
        file.add_item(sub, "s", day(6));
        file.move_items(&[a, b], false).unwrap();
        assert_eq!(drawn(&file, sub, &[]), ["a", "b", "s"]);
        file.move_items(&[a, b], false).unwrap();
        file.move_items(&[a, b], false).unwrap();
        assert_eq!(drawn(&file, top, &[]), ["[Sub]", "a", "b"]);
        assert_eq!(drawn(&file, sub, &[]), ["s"]);
    }

    /// `⌥→` groups items of a top-level group where the first stood, and
    /// not items already in a nested group; `⌥←` takes some out, right
    /// under the group, and all of them — or the group itself — flattens
    /// it into its place.
    #[test]
    fn items_group_and_ungroup() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "A");
        let a = file.add_item(top, "a", day(6));
        let b = file.add_item(top, "b", day(6));
        let c = file.add_item(top, "c", day(6));
        let d = file.add_item(top, "d", day(6));
        let sub = file.group_items(&[b, c]).unwrap();
        assert_eq!(file.group(sub).unwrap().name, NEW_GROUP);
        assert_eq!(drawn(&file, top, &[]), ["a", "[New group]", "d"]);
        assert_eq!(drawn(&file, sub, &[]), ["b", "c"]);
        assert!(file.group_items(&[b]).is_none(), "one deep");
        assert!(file.group_items(&[a, b]).is_none(), "one group at a time");

        assert!(file.outdent(&[b]));
        assert_eq!(drawn(&file, top, &[]), ["a", "[New group]", "b", "d"]);
        assert!(!file.outdent(&[a]), "already at the top");
        assert!(file.outdent(&[c]));
        assert!(file.group(sub).is_none(), "nothing left open in it");
        assert_eq!(drawn(&file, top, &[]), ["a", "c", "b", "d"]);

        let sub = file.group_items(&[c, b]).unwrap();
        assert!(file.ungroup(sub));
        assert_eq!(drawn(&file, top, &[]), ["a", "c", "b", "d"]);
        assert!(!file.ungroup(top));
        let _ = d;
    }

    /// A priority set moves the item to the end of its level's run when
    /// it stood out of order — and leaves it be when it did not.
    #[test]
    fn a_priority_keeps_the_list_in_order() {
        let mut file = TodoFile::new(Path::new("/r"));
        let g = file.add_group(None, "G");
        let ids: Vec<u64> = ["a", "b", "c"]
            .iter()
            .map(|t| file.add_item(g, t, day(6)))
            .collect();
        file.set_priority(ids[2], 2);
        assert_eq!(drawn(&file, g, &[]), ["c", "a", "b"]);
        file.set_priority(ids[1], 1);
        assert_eq!(drawn(&file, g, &[]), ["b", "c", "a"]);
        file.set_priority(ids[0], 2);
        assert_eq!(drawn(&file, g, &[]), ["b", "c", "a"], "in order already");
        file.set_priority(ids[1], 0);
        assert_eq!(drawn(&file, g, &[]), ["c", "a", "b"]);
    }

    /// Pasted items go after the one named, in their order — or to the
    /// top of the group — a nested group standing where it stood.
    #[test]
    fn placed_items_land_after_the_one_named() {
        let mut file = TodoFile::new(Path::new("/r"));
        let g = file.add_group(None, "G");
        let h = file.add_group(None, "H");
        let a = file.add_item(g, "a", day(6));
        let b = file.add_item(g, "b", day(6));
        let sub = file.add_group(Some(g), "Sub");
        file.group_mut(sub).unwrap().before = Some(b);
        let x = file.add_item(h, "x", day(6));
        let y = file.add_item(h, "y", day(6));
        let moved: Vec<Item> = [x, y]
            .iter()
            .map(|id| file.item(*id).unwrap().clone())
            .collect();
        file.delete_item(x);
        file.delete_item(y);
        file.place(moved.clone(), g, Some(a));
        assert_eq!(drawn(&file, g, &[]), ["a", "x", "y", "[Sub]", "b"]);
        file.delete_item(x);
        file.delete_item(y);
        file.place(moved, h, None);
        assert_eq!(texts(&file.shown_items(h, &[])), ["x", "y"]);
        // Its item gone, a nested group stands before the next one.
        file.add_item(g, "c", day(6));
        file.delete_item(b);
        assert_eq!(drawn(&file, g, &[]), ["a", "[Sub]", "c"]);
    }

    /// Deleting a group takes everything under it.
    #[test]
    fn deleting_a_group_takes_its_subtree() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "A");
        let sub = file.add_group(Some(top), "B");
        let keep = file.add_group(None, "C");
        file.add_item(sub, "x", day(6));
        file.add_item(keep, "y", day(6));
        assert_eq!(file.size(top), 1);
        file.delete_group(top);
        assert_eq!(file.groups.len(), 1);
        assert_eq!(file.items.len(), 1);
        assert_eq!(file.items[0].text, "y");
    }

    /// `⌥↓` on a nested group walks it as an item goes: past the items
    /// and groups beside it — never into one — then off its group's end
    /// onto the start of the next; `⌥↑` back. It stops at the last
    /// group's end: a nested group stays nested.
    #[test]
    fn a_nested_group_moves_as_an_item_does() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "A");
        let a1 = file.add_item(top, "a1", day(6));
        let sub = file.add_group(Some(top), "Sub");
        file.add_item(sub, "s1", day(6));
        file.group_mut(sub).unwrap().before = Some(a1);
        file.add_item(top, "a2", day(6));
        let other = file.add_group(Some(top), "Other");
        file.add_item(other, "o1", day(6));
        let next = file.add_group(None, "B");
        file.add_item(next, "b1", day(6));
        assert_eq!(drawn(&file, top, &[]), ["[Sub]", "a1", "a2", "[Other]"]);

        assert!(file.move_group(sub, false));
        assert_eq!(drawn(&file, top, &[]), ["a1", "[Sub]", "a2", "[Other]"]);
        file.move_group(sub, false);
        file.move_group(sub, false);
        assert_eq!(drawn(&file, top, &[]), ["a1", "a2", "[Other]", "[Sub]"]);
        assert_eq!(drawn(&file, other, &[]), ["o1"], "past it, not into it");
        assert!(file.move_group(sub, false));
        assert_eq!(drawn(&file, next, &[]), ["[Sub]", "b1"]);
        assert_eq!(drawn(&file, sub, &[]), ["s1"], "its items with it");

        assert!(file.move_group(sub, true));
        assert_eq!(drawn(&file, top, &[]), ["a1", "a2", "[Other]", "[Sub]"]);

        // Down through B to its end, and no further.
        file.move_group(sub, false);
        file.move_group(sub, false);
        assert_eq!(drawn(&file, next, &[]), ["b1", "[Sub]"]);
        assert!(!file.move_group(sub, false), "nowhere past the last");
        assert_eq!(file.parent_of(sub), Some(next));
    }

    /// A top-level group moves past the one beside it, never into it; the
    /// first nested group goes no higher than the top of the list.
    #[test]
    fn a_top_level_group_moves_past_its_neighbours() {
        let mut file = TodoFile::new(Path::new("/r"));
        let a = file.add_group(None, "A");
        let sub = file.add_group(Some(a), "Sub");
        file.add_item(sub, "s1", day(6));
        let b = file.add_group(None, "B");
        let c = file.add_group(None, "C");
        assert!(file.move_group(c, true));
        assert_eq!(file.top_groups(), [a, c, b]);
        assert!(file.move_group(a, false));
        assert_eq!(file.top_groups(), [c, a, b]);
        assert_eq!(file.parent_of(sub), Some(a), "its nested groups with it");
        assert!(!file.move_group(b, false));
        file.move_group(a, true);
        assert!(!file.move_group(a, true));

        assert!(!file.move_group(sub, true), "it stays nested");
        assert_eq!(file.top_groups(), [a, c, b]);
    }

    /// `⌥→` on one item makes it a nested group where it stood, named for
    /// it and at its priority — the item gone — unless an agent is on it,
    /// when it is kept as the first thing in it.
    #[test]
    fn an_item_becomes_a_group_of_its_name() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "A");
        file.add_item(top, "a", day(6));
        let x = file.add_item(top, "storyline prompt", day(6));
        file.item_mut(x).unwrap().priority = 2;
        file.add_item(top, "b", day(6));
        let sub = file.item_to_group(x).unwrap();
        assert!(file.item(x).is_none());
        let g = file.group(sub).unwrap();
        assert_eq!(
            (g.name.as_str(), g.priority, g.parent),
            ("storyline prompt", 2, Some(top))
        );
        assert_eq!(drawn(&file, top, &[]), ["a", "[storyline prompt]", "b"]);
        assert!(drawn(&file, sub, &[]).is_empty());

        let linked = file.add_item(top, "agent thing", day(6));
        file.item_mut(linked).unwrap().agent = Some("a1".into());
        let kept = file.item_to_group(linked).unwrap();
        assert_eq!(file.group(kept).unwrap().name, "agent thing");
        assert_eq!(drawn(&file, kept, &[]), ["agent thing"]);

        let inner = file.add_item(sub, "inner", day(6));
        assert!(file.item_to_group(inner).is_none(), "one deep");
    }

    /// A new nested group stands right after the row it was made on.
    #[test]
    fn a_new_group_stands_after_the_row_it_was_made_on() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "A");
        let a = file.add_item(top, "a", day(6));
        file.add_item(top, "b", day(6));
        let one = file.add_group_after(Some(top), "One", Some(Child::Item(a)));
        assert_eq!(drawn(&file, top, &[]), ["a", "[One]", "b"]);
        file.add_group_after(Some(top), "Two", Some(Child::Group(one)));
        assert_eq!(drawn(&file, top, &[]), ["a", "[One]", "[Two]", "b"]);
        file.add_group_after(Some(top), "End", None);
        assert_eq!(
            drawn(&file, top, &[]),
            ["a", "[One]", "[Two]", "b", "[End]"]
        );
    }

    /// A nested group's priority resets every item in it and moves the
    /// group as an item's would; one item set after that keeps its own;
    /// none leaves the group where it stands.
    #[test]
    fn a_nested_groups_priority_trickles_down() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "A");
        let a = file.add_item(top, "a", day(6));
        file.item_mut(a).unwrap().priority = 2;
        let b = file.add_item(top, "b", day(6));
        let sub = file.add_group(Some(top), "Sub");
        let s1 = file.add_item(sub, "s1", day(6));
        let s2 = file.add_item(sub, "s2", day(6));
        file.item_mut(s2).unwrap().priority = 4;
        assert_eq!(drawn(&file, top, &[]), ["a", "b", "[Sub]"]);

        file.set_group_priority(sub, 1);
        assert_eq!(file.group(sub).unwrap().priority, 1);
        assert!([s1, s2]
            .iter()
            .all(|id| file.item(*id).unwrap().priority == 1));
        assert_eq!(drawn(&file, top, &[]), ["[Sub]", "a", "b"]);

        file.set_priority(s2, 3);
        assert_eq!(file.item(s2).unwrap().priority, 3, "overridden");
        file.set_group_priority(sub, 2);
        assert!([s1, s2]
            .iter()
            .all(|id| file.item(*id).unwrap().priority == 2));
        // An item set urgent goes ahead of the group, which ranks high.
        file.set_priority(b, 1);
        assert_eq!(drawn(&file, top, &[]), ["b", "[Sub]", "a"]);

        file.set_group_priority(sub, 0);
        assert_eq!(drawn(&file, top, &[]), ["b", "[Sub]", "a"], "stays put");
        assert_eq!(file.item(s1).unwrap().priority, 0);
    }

    /// Ticking a nested group ticks everything open in it, keeping what
    /// was ticked before as it was; ticking it again opens only what was
    /// ticked while the modal has been up.
    #[test]
    fn a_nested_group_ticks_and_unticks_as_one() {
        let mut file = TodoFile::new(Path::new("/r"));
        let top = file.add_group(None, "A");
        let sub = file.add_group(Some(top), "Sub");
        let s1 = file.add_item(sub, "s1", day(6));
        let s2 = file.add_item(sub, "s2", day(6));
        let old = file.add_item(sub, "old", day(1));
        file.toggle(old, at(2, 9));
        file.toggle(s1, at(6, 8));

        let ticked = file.toggle_group(sub, at(6, 10), &[s1]);
        assert_eq!(ticked, [s2]);
        assert!(file.complete(sub));
        assert_eq!(file.item(s1).unwrap().done, Some(at(6, 8)), "kept");

        let held = [s1, s2];
        let opened = file.toggle_group(sub, at(6, 11), &held);
        assert_eq!(opened, [s1, s2]);
        assert!(
            file.item(old).unwrap().done.is_some(),
            "another day's stays"
        );
        assert_eq!(drawn(&file, sub, &[]), ["s1", "s2"]);
    }
}
