# How it works

<sub>[← README](../README.md) · [Keys](keys.md) · [Commands](commands.md) · [Sessions](sessions.md) · [Configuration](configuration.md) · [How it works](how-it-works.md)</sub>

- **Relative links in the host terminal.** On local sessions, orion reports the displayed
  agent or shell's checkout root through OSC 7, so the host terminal can resolve relative
  file links. With no attached session it reports the selected checkout; on exit it restores
  orion's launch directory. This follows checkout changes, not `cd` inside a child shell.
  SSH sessions leave the host's directory unchanged rather than label remote paths as local.
- **Detached daemon (tmux-style).** A background `orion` daemon owns every PTY, so agents keep running
  when the TUI closes. The TUI is a client that attaches over a unix socket (`$XDG_RUNTIME_DIR/orion/`
  or `/tmp/orion-<uid>/`, mode 0700). Quit the TUI, relaunch later, and your sessions are still alive
  with scrollback replayed. When the daemon swaps the process under a session you are looking at — a
  restart, or the `orion worktree` relocation at the end of a turn — the pane is rebound to the new
  one on its own. Moving the cursor onto a live session — a row on the grid, or a worktree or
  project switch that brings one back — attaches it on the keypress; only a session the
  idle reaper took waits a moment, so that walking past its row doesn't boot a CLI. The screens of the
  last six sessions shown are kept, so returning to one paints on the same frame and fetches only the
  bytes it missed instead of replaying the whole ring. Between them they may hold about 12 MB of grid;
  past that the oldest give up their scrollback and keep only the screen (a fiftieth of the size), and
  scrolling up in a pane that came back that way replays its ring once to get the history back.
- **A key never waits on git, the disk or the DAEMON.** Everything a keypress can start that takes
  longer than a frame runs off the event loop and lands when it is done. The DIFF VIEWER (`⌘E`), the
  FILE FINDER (`⌘P`), its grep view (`⌘⇧F`) and the TREE BROWSER (`⌘B`) open on the keypress and fill in
  when `git status` / `git ls-files` answer — what is typed meanwhile is kept and applied — and a
  file's diff, a search and a preview are read on the blocking pool: the pane keeps what it showed
  for up to 60 ms, which is longer than a read takes, and says `loading…` past that. The DIFF VIEWER
  opens on the list the changed-files badge's last `git status` found (read again whenever THE GIT
  WATCHER sees the checkout change; its own `git status` still runs, and the reader keeps their place
  when it lands), so the first diff is being
  read while the list is checked rather than after — on a ten-thousand-file checkout `⌘E` went from
  260 ms of frozen UI to a list in 2 ms and a diff in 60. It reads the row after the cursor ahead and
  keeps what it has read (2 MB at most, gone with the modal), so `↓` paints the next diff on the
  keypress and re-reads it behind. List filters rank with `orion-fuzzy`, a crate of its own only so
  that a dev build compiles it optimised: 27 ms a keystroke over ten thousand paths became 5. `git grep` waits 40 ms for the
  next character, streams, and is killed at 200 hits or when the query moves on. A browser `open` and
  a clipboard `pbcopy` are started and left to finish. Rename, archive, unarchive, delete and close
  are OPTIMISTIC UPDATES: the row changes on the keypress, by way of the same upsert or removal the
  DAEMON is about to broadcast, and an Error puts it back and says why. FRAME PACING is a token
  bucket rather than a fixed 16 ms tick — three frames may go out 2 ms apart, a token comes back
  every 16 ms — so a key's frame and its answer's follow each other, while sustained PTY output still
  paints at 60 fps; a key that only goes to the PTY paints nothing of its own; and the DAEMON flushes
  PTY output that breaks a silence at once instead of holding it 5 ms to coalesce. A typed character
  echoes in 2 ms in a release build (3.5 ms in a debug one), where it was 20 (25).
- **…and that is measured, not felt.** `ORION_PERF_LOG=<file>` turns on the INPUT LATENCY PROBE: one
  JSON line per input (how long its handler held the loop), per frame (draw time, what it showed, and
  how long each input waited for it) and per DAEMON event. `make perf` drives the real TUI through
  every view, modal and verb inside a private tmux — isolated daemon, a clone of this repository as
  the checkout, a stand-in agent with a full 1 MB ring — and prints handler / paint / settle / echo
  per step plus the peak RSS of the TUI and the DAEMON; `python3 scripts/perf/report.py BEFORE AFTER`
  compares two runs. A change to anything on a key path is judged by that table.
- **Every pane is the same truecolor terminal.** A session paints orion's own grid, not the terminal
  orion runs in, so the daemon tells each child `TERM=xterm-256color` and `COLORTERM=truecolor` and
  drops any `NO_COLOR` / `FORCE_COLOR` it inherited. An agent launch runs through your login shell
  (`$SHELL -l -i -c 'unset …; export …; claude …'`) so it sees your real PATH — and your aliases and
  functions: a `claude` that `.zshrc` reroutes through a wrapper launches exactly as it does when typed
  — and restates all three after your profile has run, along with the harness's own `env` (a second
  Claude account's `CLAUDE_CONFIG_DIR`), so a profile can't undo it. Claude Code takes a stray `NO_COLOR` —
  exported by the agent shell the daemon was first started from, or by a login-only profile no
  interactive terminal sources — as "no colour" and paints its whole UI in the default foreground while
  the TUI around it stays coloured; the TUI still honours its own `NO_COLOR` on the way out, so a user
  who wants none keeps none.
- **Client and DAEMON must agree on the PROTOCOL VERSION.** IPC frames are positional msgpack, so any
  change to the shared types bumps `PROTOCOL_VERSION` (`crates/orion-core/src/protocol.rs`) and the
  handshake refuses a mismatched pair — the DAEMON answers `Incompatible`, the TUI bails, and the
  VERSION SKEW message names both binaries. Which side is stale decides the fix, and getting it
  backwards costs an afternoon: when the DAEMON is the *older* build, `orion kill` and relaunch is the
  whole remedy (it stops every live session on the way). A DAEMON that can't take the `Shutdown`
  request gets SIGTERM instead, at the pid the kernel reports on the other end of the socket or, when
  it can't say, at the pid in its pidfile — which can't come first, because macOS's tmp cleaner deletes
  regular files in `/tmp` after three idle days but spares sockets, so the DAEMON touches its pidfile
  hourly and puts it back if it vanishes. When the DAEMON is *ahead* of the `orion` you
  just ran, `orion kill` does nothing for you — a live instance respawns its DAEMON from its own
  binary, so the skew survives every restart, and the fix is to install the DAEMON's build over yours
  (`make install` from that checkout) instead. The usual shape in a checkout is a `make dev` DAEMON out
  of `target/debug` while your PATH still finds an older `orion` from the last `make install`.
- **RECENCY ORDER stamps every row.** A session is stamped when it last did anything, a worktree carries
  the newest stamp of its sessions, and a project the newest of its worktrees — which is why the lists
  sort themselves most-recent-first. The one fixed seat is the ROOT WORKTREE, always the first worktree
  row.
- **Projects → worktrees → sessions.** All work happens in the main checkout or a git worktree.
  Worktrees are real (`git worktree add/remove`), created under
  `<repo>/../<repo-name>-worktrees/<branch>` and branched from origin's freshly
  fetched `dev` when it has one, else its default branch (`origin/HEAD`),
  unless `orion worktree --base` names another start — a branch origin has means origin's fetched
  copy, so `--base main` is `origin/main` and never the checkout's local `main` (no `origin`, or a
  fetch that fails: the checkout's HEAD). A project's **Base branch** (Settings → Projects)
  is a standing `--base` for its every worktree nobody names one for, for the odd repo where that is
  the wrong branch, or that has no origin — resolved the same way, and
  falling back to `origin/HEAD` in a repo that has no branch of that name.
- **A branch reads as what it added — the COMMIT LIST.** The DIFF VIEWER (`⌘E`) lists the
  checkout's own commits, newest first: `git log --first-parent --no-merges <merge-base>..HEAD`,
  measured against the base worktrees are cut from — the project's **Base branch**
  (origin's copy first), else origin's `dev`, else `origin/HEAD`, else the branch the ROOT WORKTREE is on — as the
  checkout last fetched it, since the list never fetches. First parents walk the line the branch was
  committed on and never into a merged branch's history; `--no-merges` drops the merges themselves:
  a branch that merged `main` in to keep up lists only its own work. HEAD is all it needs, so a
  detached checkout lists the same way. Over the commits sits **Uncommitted changes** while the
  checkout is dirty, the view `⌘E` always opened on and still does then; a clean checkout opens with
  every commit ticked. What is on screen is a scope: the cursor's row with nothing ticked — a
  commit against its first parent, its message heading each diff — or the ticked rows, read
  TOGETHER: rows side by side on the branch are one range, `git diff <first
  parent of the oldest> <newest>` (the working tree, for the uncommitted row); an unticked commit or
  a merge between two starts another range, and a file two ranges touch reads as each range's diff
  in turn, so a commit left out never comes back in a diff that runs across it. A range down to the
  branch's first commit is taken from the merge-base at its newest end instead, which keeps it one
  diff across merges of the base — every commit ticked is exactly the branch's diff. Each scope's
  file list is read before it goes up, and every diff walked is taken against it. The list is read
  in the same background job as the viewer's `git status`, and a branch past 50 commits is read 50
  at a time, the next page when the cursor reaches `… N older commits` — `git log` diffs each
  commit it lists to count its lines, so three hundred commits are never diffed to show six. A pull
  request is read the same way (`event_loop::open_pr_review`), its head fetched by its pull ref
  (`refs/pull/N/head`) when the project's repo lacks it.
- **A branch's conflicts are worked out locally — `conflicts::local`.** As the DIFF VIEWER opens,
  a background job runs `git merge-tree --write-tree` on the branch's HEAD (a pull request's tip,
  for its viewer) and its base — the pull request's base once its page is read, else the one the
  COMMIT LIST measures against — and the files it names wear `U` in the list and are counted on the
  viewer's top line, beside the branch's pull request and its checks. Nothing is checked out or
  fetched: base sync keeps origin's copy of the base fresh, so this works before a pull request
  exists and needs no network. Answers are kept by the two commits' SHAs, so opening the viewer
  again on the same commits costs two `rev-parse`s. The PR FIXER asks the same of a pull request it
  sends an agent to — its head against its base, the head fetched by its pull ref when the repo
  lacks it — as soon as it is seen to conflict, and names the files in the agent's prompt; a send
  whose answer is still out waits for it and goes on the next git tick. `Enter` on a `U` file opens the CONFLICT
  RESOLVER on the checkout (`conflicts::resolve_in`), unless an `autofix-<n>` is already on the
  pull request. `Enter` on the diff edits its file in the built-in editor at the line at the top of
  the pane (`DiffView::file_at_line`, the same line `⌘O` opens at); when the editor closes, the
  viewer reads its scope again — the file list too where the working tree is part of it — the
  cursor kept on the file and the diff on the same row (`git_diff::reload`).
- **The diff pane is read, not paged — `diff_doc`.** A file's `git diff` is read once, as it lands,
  into lines that say what they are: its headers into the facts on the pane's edge (added, renamed
  from, `+20 −3`), each `@@` into the line it starts on, each line of code into its old and new
  numbers and its syntax runs. Drawing wraps every line at the pane's width — code at a word where
  that leaves the row half full — and the pane scrolls by rows, counted once per width and cached,
  so a 20 000-line diff scrolls as cheaply as a short one.
- **Worktrees made outside orion show up anyway — WORKTREE SYNC.** Every 2 s the DAEMON mtime-probes
  the git files a worktree operation touches — the repo's shared `.git/HEAD`, the `.git/worktrees`
  directory, and each linked checkout's own `HEAD` — and only when the newest of those stamps has moved
  does it spend a `git worktree list` and reconcile the rows. So an agent that runs `git worktree add`
  itself, a `git checkout` you did in another terminal, or a worktree someone removed lands on the
  grid within a couple of seconds without a restart, while an idle repo costs nothing but a few
  `stat` calls (`ORION_WORKTREE_SYNC_MS` overrides the 2 s beat; the e2e tests turn it down to
  100 ms). This structural sync, and the fetch of `origin` a SPARE WORKTREE follows its base
  by (below), are the *only* git polling the DAEMON does — the base sync, the checkouts' reads and
  the pull request lookups further down are the TUI's own.
- **A checkout's changes show as they happen — THE GIT WATCHER.** The TUI watches the selected
  checkout with FSEvents — its files, leaving out `.git`'s objects and logs, `node_modules`,
  `target` and the other build dirs, and the HEAD, index and refs that say what it is (for a linked
  worktree, under the main repo's `.git`) — and reads it again half a second after a change: the
  badge, the band's `*3 +40 −2 ⇡1` and the DIFF VIEWER's list follow an agent's edits with no poll.
  A read is `git status`, then only what moved: `git rev-list` for `⇡⇣` when HEAD or the base names
  another commit (read from the ref files, no process), `git diff --numstat` when the status or a
  changed file did. The selected checkout is read on every selection and, as a safety net, every
  15 s while you look; every other band as it comes on screen when its last read is a minute old,
  and once a minute while you look. With the window in the background a change is read at most
  every 30 s; while you are away, not until you are back.
- **A checkout keeps step with its remote on `p` and `⇧P` — a PULL and a PUSH.** orion fetches when it
  cuts a worktree, when the WORKTREE PICKER opens, on `p` or `⇧P`, and through BASE SYNC: as you
  switch to a project, or come back to the window on it, once its last fetch is half an hour old
  (`base_fetch`), and at once after a merge from the PULL REQUESTS MODAL, the project's ROOT WORKTREE
  fetches origin, and, when it is on the base branch with nothing in the way, fast-forwards onto it
  (`base_sync.rs`). A project you don't visit is not fetched, and nothing is fetched while you are
  away. A band rule's `⇡⇣` count against whatever the last fetch left. `p` runs `git fetch` and then `git merge --ff-only @{u}` in the band's
  checkout — the TUI's git, run in a session of its own with stdin closed, so an `ssh` passphrase
  prompt fails instead of painting over the screen — rather than `git pull`, so `pull.rebase` /
  `pull.ff` can't change what it does: a branch only ever moves forward onto its upstream, and one that
  has diverged, or has uncommitted changes git would overwrite, is left alone with the reason in the
  FLASH. A branch that tracks nothing (linked worktrees are cut `--no-track` until the New-PR form
  pushes them) fetches origin alone; worktrees share their remote-tracking refs, so that one fetch
  brings `⇣` current on every band of the project. `⇧P` is the same the other way: fetch, then `git push
  <remote> refs/heads/<b>:<merge>` to exactly what `branch.<b>.remote` / `.merge` name — so
  `push.default` can't change it — only when the branch is simply ahead, never a force, and held for a
  second `⇧P` when that upstream is the base branch — which sends exactly the commit it was held at,
  holding again if HEAD has moved. A branch that tracks nothing is published to origin with
  `--set-upstream`; a fork's pull request checkout, on its read-only `refs/pull/N/head`, pulls but is
  never pushed.
- **A new worktree sets itself up — the SETUP COMMAND.** A project's `setup_command`, written into its
  `projects` entry by hand (no row sets it). Each worktree the DAEMON creates — `orion worktree`, the QUICK PROMPT's fresh worktree,
  a PR SESSION's checkout — runs it once, after its `.env` links, in a SETUP TERMINAL: a terminal row
  in its band (`TerminalTab.setup`) spawned through the same `$SHELL -l -i -c` as a run, with no time
  cap and nothing waiting on it but **Start stack**. Its row reads `setting up…`, goes on a clean exit,
  and otherwise stays as a red `setup failed (1)` holding its PTY for the attach that wants to read why.
  A `StartRun` while it runs is queued on the setup's row (`run.run_queued`, which every client's
  footer says) and starts the run once the setup exits cleanly; a `StopRun` meanwhile calls it off.
  See [Configuration](configuration.md#setup-command).
- **The next worktree is already there — the SPARE WORKTREE.** For the project used most recently
  in the last day — one spare in all — the DAEMON keeps one checkout ahead of you: cut from the **Base branch**, set up, with `claude`
  booted in it on the `⌘N` account at that account's default model and effort, sitting at its
  prompt, under the name `orion-spare-<id>` (branch and directory both). It has no rows, the
  worktree sync leaves it out, and so does every branch list. A launch into a new worktree — `⌘⇧N`,
  the box's **+ new worktree**, a Linear launch — sends its harness, model, effort and mode with its
  `CreateWorktree`; when they are the ones the spare's CLI booted with and the branch name is free,
  the DAEMON takes the spare instead of cutting: `git branch -m` to the launch's branch (the
  directory keeps its name), the row goes out, a setup still running becomes the worktree's setup
  row, and the `CreateAgent` that follows adopts the booted CLI and types the task in as its first
  turn — once the CLI has fired its `SessionStart` and its screen has sat still for half a second, so
  nothing goes into a CLI still starting. A CLI that never says it booted within a minute is put
  down and the task boots a fresh one, as a cold launch would. A new spare is cut behind it. A
  launch on another account, model or effort, in plan mode, onto a branch that exists, or for a pull
  request is cut cold and leaves the spare for the next. When the base moves (`origin`
  is fetched for it every half hour, five minutes after a visit, never while you are away, and a fetch
  the base sync made in the repo counts) or the **Base branch** setting changes, an untaken spare is
  `git reset --hard` to the new base and its CLI restarted; a taken one is never touched. At boot a
  spare the last DAEMON left fully set up is kept and anything else of one is removed; removing a
  project removes its spare. The footer's memory readout counts the spares. See
  [Configuration](configuration.md#spare-worktrees).
- **A worktree runs its own project — the RUN COMMAND.** The TUI finds what there is to start in
  the checkout itself (`run_targets`: a Justfile's `start` recipes, its modules' among them, then
  `package.json` workspaces' `dev` scripts, a Makefile, a compose file — small text files, no
  process) and, with several, asks which; no setting names one. `⌘⇧S`, or **Start stack** in a row's, a band's or the project tab's right-click menu,
  sends the pick as `StartRun`'s `command`, and the DAEMON starts it — once the worktree's setup,
  if any, has finished — in a RUN TERMINAL — a terminal row
  that carries its command and spawns `$SHELL -l -i -c '<run>'` instead of an interactive shell — so the
  PTY's life is the worktree's RUNNING state, broadcast as that terminal's `alive` and drawn as its
  row's `▶`; **Stop stack** writes a `^C` into that PTY so the run's own trap winds down, broadcasts
  the row as stopping (`stopping_until`, the moment of the kill, which every client counts down to),
  and drops the row once the run has wound down — killing the process tree first on a second stop or
  after two minutes. The idle reaper and the prewarm sweep leave that terminal alone. A run that
  exits with nobody stopping it takes its row with it and the checkout's compose projects down, a
  failure warned of with its output saved to `state/runs/`; a command starts only when you pick
  **Start stack**, `orion run` asks, or boot starts again a run the daemon's end cut off
  (`terminals.run_wanted`). STACK STATUS (`stacks`) works out each checkout's stack — up, starting,
  stopping or down — from the run, `docker ps` and `lsof`, and sends it as `StackStatuses`: docker is
  followed through one `docker events` stream (`docker ps` on a change, while a stack is starting or
  stopping, and once a minute), `lsof` runs while a stack is starting or stopping and otherwise every
  30 s with a client connected, every minute with none — and none of it, but a `docker ps` when a
  client connects, while no checkout has a run, running containers, ports its runs served or a compose
  file. A stack up two hours with nothing happening in
  its checkout is stopped (`stacks.idle_stop`). The DAEMON reads a run's output for the localhost addresses it prints and sends
  their ports on its row (`run.ports`, kept as the lines scroll away, reset by a new start): the run
  line's `:3000` links, the first of them ⌘O's **Open app**. **Restart stack** is `RestartRun`: the
  same stop, marked a restart (`run.restarting`), whose end starts the run again in its row rather
  than dropping it. See
  [Configuration](configuration.md#starting-the-app).
- **Agents boot `claude`, `codex`, `cursor-agent`, `grok`, `opencode`, or a custom registry program.** Creating an agent through **New agent — choose harness** first asks which CLI to
  run, then opens the QUICK PROMPT set to it, and the launch spawns it in the worktree.
  Restored agents resume with `claude --resume <session-id>` /
  `codex resume <session-id>` / `cursor-agent --resume <session-id>` (falling back to a fresh session
  when the old one is gone) / `opencode --session <session-id>` / `grok --resume <session-id>` (Grok's
  hooks report it as `sessionId`). A session's id is saved only once a turn has run in it — the CLI writes the transcript a
  resume reads on the first prompt — so a CLI booted and never used resumes as nothing. Claude
  ids are checked against the transcripts on disk before the spawn — in the config dir a harness's
  `env` pins, for a second Claude account — and one with none boots fresh;
  any resume that exits with an error within 10 s of its spawn is respawned fresh, unless its Claude
  transcript is still there (then the id is kept, and the pane shows why the CLI quit). A Claude
  session sent to Claude's own background (`/background`) is the exception to resuming: its worker
  keeps the pane's `ORION_*` env, so hooks — and the forked session id — still land on the same
  row, but `claude --resume` refuses a session that runs in the background. When Claude holds a job
  dir for the id (`~/.claude/jobs/<first 8 of the id>/`), the DAEMON asks `claude agents --json`
  before the spawn, and an id listed as a `background` session opens as `claude attach <id>`
  instead — the live conversation, which detaching (Ctrl+Z) or archiving the row leaves running. A
  refused resume the job-dir look missed is asked about the same way and re-opened attached. An AGENT created from the PULL REQUESTS MODAL also receives the PR URL and a PR-only
  work rule — Claude through `--append-system-prompt` and Grok Build through `--rules` on every spawn, Codex, Cursor and OpenCode as the first prompt of
  their cold spawn (their transcripts carry it through a resume); orion persists that URL.
- **Status via agent-CLI hooks, not MCP.** At agent spawn, orion merges managed hooks into the
  worktree's `.claude/settings.local.json` (Claude Code) or `.cursor/hooks.json` (Cursor CLI), and into
  `~/.codex/hooks.json` (Codex — codex records hook approvals against the hook file's path, so a
  per-worktree file would re-prompt forever; from its home, you approve orion's hooks once at codex's
  "Hooks need review" prompt and every later worktree is silent). Groups are tagged `_orionManaged`,
  user hooks preserved, rebuilt each spawn. Grok Build reads every `*.json` in `~/.grok/hooks/`
  (`$GROK_HOME/hooks/`) with no trust prompt — a project's own `.grok/hooks` would wait on
  `/hooks-trust` — so orion writes one file of its own there, `orion.json`, whole, and only when it
  differs. Each hook is a fail-soft curl to the daemon's loopback HTTP
  endpoint, authenticated with a per-boot bearer token injected into the agent's environment only.
  The checkout's own files (`.claude/settings.local.json`, `.cursor/hooks.json`,
  `.cursor/rules/orion-title.mdc`) are listed in the clone's `.git/info/exclude` as orion writes them —
  local to the clone, never committed — so they never show in `git status` or the CHANGES view.
- **…plus the progress bar, for the cancel no hook reports.** Escaping out of a turn fires no `Stop` and
  suppresses the idle notification that normally un-sticks one, so orion also reads the CLI's terminal
  progress-bar escapes (OSC 9;4) straight off the PTY. That signal survives a cancel, and it stays busy
  while a permission prompt is open — so it can't mark an agent done while it is actually waiting on you.
  A session launched with its first prompt is shown running from the moment it spawns, and the one
  progress clear its CLI prints while it boots is ignored — even when the CLI's `SessionStart` hook,
  which travels a different path, lands ahead of it — so a launch never flashes green, or rings the
  done sound, a second after it starts.
- **…and the IDLE PROMPT, which is a hold rather than a finish.** Claude posts a
  `Notification{idle_prompt}` after roughly 60 s parked at the input box with nobody touching the
  keyboard, and that is the notification which un-sticks a turn that ended without a `Stop` — a
  rejected prompt, an escape mid-turn. Since Claude Code 2.1 the Agent tool runs subagents in the
  *background*, so it also fires while workers are still going: the foreground turn ended and the input
  box came back, but the session is anything but done. So orion treats an IDLE PROMPT as a hold —
  exactly the hold a gated `Stop` gets — whenever any subagent is still tracked, and only a set that
  has gone quiet is ever presumed orphaned and finished on the strength of it.
- **…and the USAGE LIMIT, which is a stop that waits on you.** A Claude turn that ends on an API
  error fires `StopFailure` instead of `Stop`. When the error is the account's — a usage limit, a
  billing stop, a held account — the row goes red with the limit recorded on it as the reason,
  ahead of the status edge, so the FEEDBACK SOUND's desktop notification can name it; any other
  error ends the turn like a `Stop`. The stopped turn's own progress clear and the idle
  notification a minute later leave the row red; the next prompt or foreground tool call — Claude
  Code's own continuation at the reset among them — takes it out of red, and the limit with it.
  **Continue on** carries the session to another Claude account: its transcript is copied into
  that harness's config dir and resumed there. See [Sessions](sessions.md#usage-limits-and-a-second-account).
- **The STOP GATE's four graces, on a 30 s tick.** A `Stop` (or an IDLE PROMPT) is held while
  `SubagentStart`s outnumber `SubagentStop`s, and a recheck every 30 s — fixed in the DAEMON, with no
  knob to turn it down — decides what becomes of the hold. Once the set drains and stays empty for
  180 s the session is finished; a `SubagentStart` that lands within 30 s of a finish instead heals it
  back to running, on the reading that the `Stop` raced that subagent's own POST. When the set never
  drains, a subagent that has shown no sign of life for 30 min — no `SubagentStart`/`SubagentStop`, no
  subagent tool traffic — is presumed killed and the turn finishes anyway. That last grace is why a
  session whose worker died can sit working far longer than you expect, and it is generous on purpose:
  one silent `cargo test` can run for many minutes, and a wrong finish is the bug it exists to prevent.
  An individually tracked subagent older than 2 h is dropped from the set outright.
- **Answering is a hook too — just not its own.** Approving a permission prompt fires nothing: the
  gated tool simply runs, and its `PostToolUse` is the first word that you said yes. So the
  `PostToolUse` group is unmatched — every tool's end reaches orion — and a tool event from the same
  origin as the open dialog (the foreground turn, or the one subagent whose prompt it was) moves the
  row from red back to working; another subagent's traffic says nothing about a dialog it did not
  raise. An `AskUserQuestion` is answered only by that tool's own `PostToolUse`: Claude runs a question
  alongside the other calls of the response that asked it, so a read-only `Bash` or `Read` batched
  beside it finishes with the question still on screen, and its tool events leave the row red. The
  one signal orion treats with suspicion is Claude's `permission_prompt` notification: Claude sends
  it from a timer once a dialog has sat 6 s with no keystroke, detached from the turn, and its
  question dialog sends the same type — so one can land just *after* the answer that closed the
  dialog. Inside 5 s of the row leaving red that notification is taken as the echo it is and
  ignored; a genuinely new dialog announces itself through `PermissionRequest` or `PreToolUse`
  first, never through that notification alone. A plan is the other dialog a `PreToolUse` opens:
  Claude's `ExitPlanMode` turns the row red as it puts the plan up for approval. It is answered
  like a permission prompt, by the next tool event of its origin. Sent back with feedback, it fires
  no `PostToolUse` at all, and Claude goes straight on revising the plan.
- **Red says why.** The hook that turns a row red carries the reason with it, and the status
  change sends it on as a WAITING REASON: the question and its options (from the
  `AskUserQuestion` call's `tool_input`), the plan (from `ExitPlanMode`'s), the tool a permission
  prompt is for, or a crash's exit code. The daemon holds the newest one per session in memory and
  drops it as soon as the row leaves red. A row still red that opens another dialog (a plan sent
  back with feedback that goes on to ask a question: no hook turns it yellow in between) has its red
  said again with the new reason. A daemon that restarted rebuilds a red row's reason from
  the dialog its transcript ends on. A question keeps every question of the ask, and a plan whose
  `ExitPlanMode` input carries no text is read from its `planFilePath`, else shown as "(plan in
  Claude)". Answering from outside the session types the keys Claude's own dialog takes: a digit for
  an option, the row after the options for your own words, `1` to approve a plan, the plan's last row
  ("Tell Claude what to change") for feedback, Esc and then your words to refuse a permission
  prompt. A single-select question whose options carry previews shows them side by side, with no row
  for your own words: a digit only moves the cursor, so a pick is its digit and Enter, and your own
  words go in as the question's notes (`n`, the words, Enter), sent with no option picked. An ask with several questions is answered tab by tab, then `1. Submit answers` on its
  review tab; an answer that leaves a question out (your words on a three-part ask) presses Esc
  instead, cancelling the dialog, and sends the words as the next turn under `You asked:` and the
  questions, so a session is never left half-answered. A session with no dialog open (stopped, or
  asked before a restart) gets the answer as its next turn instead, in words.
- **Stay awake.** <a id="stay-awake"></a>`⌘⇧A` also turns this Mac's sleep off (`pmset disablesleep 1`),
  so its sessions carry on with the lid shut and `orion ssh` from another laptop still reaches it. The
  screen still locks. The first time asks for your password in a terminal modal and installs a rule in
  `/etc/sudoers.d/orion-sleep` that lets orion run that command, and the one that undoes it, without
  asking again. Wait for the footer to say it is safe to shut the lid. Sleep comes back when you
  unlock the Mac or press a key in an orion on it; a key in an orion over ssh, `⌘⇧A` included, never
  turns it back on, since a shut Mac would sleep and drop the connection. After the minutes that
  count as away with no keys or mouse, orion keeps the Mac from dozing off on its own too, but there
  shutting the lid still puts it to sleep. It holds on battery as well: a shut laptop left awake in a
  bag gets warm and drains. Sleep something else had already turned off is left alone, and a daemon
  that restarts takes the hold over (`stay-awake` in the data dir marks it).
- **Phone bridge.** <a id="phone-bridge"></a>While you are away, a session that starts waiting on you
  — a question, a plan, a permission prompt — or crashes goes to your phone at once, as a Slack DM
  from the Orion app's bot; there is never a delay. You are away when the screen is locked (macOS's
  `IOConsoleLocked`, read from the I/O Registry in-process — every 10 s while away, and at the desk
  as the idle threshold comes due, at least every 5 s), after the set minutes with no keys or
  mouse (`HIDIdleTime`), or by hand with `⌘⇧A` until your next key in any orion. Being in a meeting is never
  away. Quiet hours and **Send to your phone while away** (Settings › Connections) hold messages
  back. A session already waiting on a question or a plan when you go away (it asked while you were
  at the desk, or in quiet hours) goes then, or as quiet hours end while you are still away: once
  per wait, never again once a message about it is up. The DM reads `● Agent · <project> · <HH:MM>`, then the session's name, then its whole last
  response from the transcript (never summarised; split into Slack's 3000-character sections, and
  continued in the thread past Slack's 50 blocks), then what it waits on. One single-select question
  is in bold with a button per option, `Type an answer…` and `or reply in this thread` under them. A
  multi-select question, or several in one ask, lists every question in bold with its options dim
  under it, and one `Answer…`. A plan shows at a glance instead of the response: its title and its `## At a glance` section — `Solves:`
  in one line, then short bullets under `Before → after`, `How` and `Your calls` — which orion's appended
  system prompt asks every Claude plan to open with (else its opening, cut near 900 characters); then
  `Approve` and `Suggest changes…`, the whole plan and the response before it in the thread. Markdown list
  items reach Slack as `•` bullets, nested ones as `◦`; a permission prompt
  `Yes` and `Type an answer…`. A button answers through the same keys an answer from orion types.
  `Type an answer…`, `Suggest changes…` and `Answer…` open a Slack modal: a text box, or for
  `Answer…` radio buttons or checkboxes per question, each with an optional "Or in your own words"
  box that wins over the picks; its submit answers every question at once. A reply in a message's
  thread answers that session in words (feedback, for a plan), and only the user who installed the
  app is listened to. A plain DM goes to the [check-in agent](sessions.md#the-check-in-agent), and so do
  words typed under a session's message (buttons still answer directly), except under
  `ORION_NO_CHECKIN`. A DM that is only `waiting` answers nothing: it posts every message still waiting again at the
  foot of the DM, oldest first, each about what its session waits on now, and updates the old copies
  to `↓ Re-sent below`, their buttons gone ("Nothing is waiting for you." when none is). After an
  answer the DM is updated in place, its buttons swapped for `✓ Sent: <what went in> · working
  again`; one that didn't go in gets `✗ Not sent: …` in its thread, and a modal submitted on a
  message already answered says "This one was already answered" inside the modal. An answer typed
  into a dialog that 20 s later still waits on the same thing (red over the same reason, its
  transcript unchanged) didn't take: the message gets its buttons back under `⚠ That didn't take:
  it's still waiting on this. Try again, or answer at your desk.` and can be answered again. A
  session that opens a newer dialog while its message about the last one is still up has that
  message updated to `↓ Moved on: a newer question is below`, its buttons gone, and the new one
  posted under it; a message already up about the same dialog is never posted twice. A session
  answered at the desk instead has its DM updated to say "Answered in Orion", its buttons gone. The
  software factory's cards follow the same away: while you are at the desk none goes to Slack, and
  each shows in orion instead (see [The software factory's cards](sessions.md#factory-cards)); as you
  go away, the ones still open go to Slack, once each, and new ones go straight there. The daemon
  holds one Socket Mode websocket to Slack (reopened with backoff when it drops), keeps which message
  is which session's (and what it was about) in its database so a reply or a modal finds its session
  after a restart, and forwards
  every message event your user token sees to the TUIs, unfiltered, for Needs you. With no tokens
  saved nothing connects and nothing polls.
- **Which of those signals you get depends on the harness.** Claude is installed with all ten hook
  groups — `UserPromptSubmit`, `Stop`, `SessionStart`, `PermissionRequest`, `Notification`, a
  `PreToolUse` on `AskUserQuestion` and `ExitPlanMode`, an unmatched `PostToolUse` (the question's answer, a permission
  prompt's approval, and the cwd probe that re-homes a session that moves seconds later instead of
  at the turn's `Stop`), `SubagentStart` and `SubagentStop`, plus `StopFailure` (the USAGE LIMIT).
  Codex gets six of them: no `Notification`, no `StopFailure` and neither `*ToolUse` group, because
  it has no `AskUserQuestion` tool and its native
  `PermissionRequest` already covers waiting on you — which also means a Codex row approved out of a
  permission prompt stays red until the turn ends. Cursor gets five camelCase events —
  `sessionStart`, `beforeSubmitPrompt`, `stop`, `subagentStart`, `subagentStop` — and no permission
  event at all; orion runs `cursor-agent --force`, so waiting-on-you is simply not detectable there
  and a Cursor session never reaches NEEDS FEEDBACK, only busy or idle. OpenCode runs TypeScript
  plugins instead of shell hooks, so orion writes one managed plugin into
  its global config dir (`~/.config/opencode/plugins/orion.ts`, or `$XDG_CONFIG_HOME/opencode/plugins/`
  — globbed at startup with no trust prompt, and always on the list whatever `OPENCODE_CONFIG_DIR` adds)
  that maps its server events onto the same names: `chat.message` → `UserPromptSubmit` (the typed text
  along for RECENT PROMPTS), `session.status` idle / `session.idle` → `Stop` (an abort ends the same way,
  so a cancelled turn finishes on its own), `permission.asked` → `PermissionRequest` and
  `permission.replied` → the gated tool's `PostToolUse` (the one hook an approval fires), and the
  `question` tool's `question.asked` / `question.replied` → `PreToolUse` / `PostToolUse`. A subagent
  session's prompts post under the root session's id with the child as the origin, so its answer is its
  own next tool event. The file is env-guarded, so an `opencode` you run outside orion loads it and
  does nothing. Grok Build fires Claude's event names with a camelCase payload (`sessionId`, `cwd`)
  and gets six of them — `SessionStart`, `UserPromptSubmit`, `Stop`, `StopFailure`, `SubagentStart`,
  `SubagentStop` — posting to `/api/hooks/grok`. It has no permission-request event and no question
  tool, and orion runs it without `--always-approve`, so a Grok session waiting on a prompt stays
  working: busy or idle and nothing else, like Cursor, but one that does stop to ask. Its tool
  events are left out — with no dialog to close, they would only cost a POST per tool call.
- **Sessions title themselves.** Create a session with the default name and the agent renames it after
  your first prompt — a 3-4 word title describing the ask (e.g. `Fix Login Redirect`), via a
  `orion rename <title>` command the CLI runs in its own turn (no extra API calls, no MCP server).
  Claude Code and Codex get the instruction injected through the `UserPromptSubmit` hook response — as
  `hookSpecificOutput.additionalContext`, the one envelope both read (the daemon sends it only while the
  session is untitled) — and OpenCode's plugin carries it into the turn's system prompt through OpenCode's
  system-transform hook; Cursor gets a managed `.cursor/rules/orion-title.mdc` project rule instead,
  since its hooks can't inject context, and Grok Build gets it in `--rules` on a fresh launch (it
  reads no passive hook's output). Grok asks before running `orion rename` until you allow it. Titling is one-shot and never clobbers a name you typed or set
  with `r` — a late agent attempt is politely declined. `orion rename --force` overrides.
- **A Claude session's own name and its row stay tied.** `/rename <name>` inside Claude Code retitles
  the row within a moment — the same name then shows on the session's row, Claude's prompt box, its
  `/resume` picker and `/rc` list, and survives a restart. Claude fires no hook for `/rename`; it
  rewrites the window title (`✳ <name>`) and writes `custom-title.json` beside the transcript, so the
  DAEMON reads that file when the PTY's title changes (and on every hook), and adopts a title Claude
  did not hold before as if you had pressed `r`. The other way round, a name set in orion — typed at
  creation, set with `r`, or chosen by AUTO-TITLE — reaches Claude on your next prompt through the
  same `UserPromptSubmit` hook reply, as `hookSpecificOutput.sessionTitle`. Whichever side changed
  last wins; a name you set in orion is never undone by re-reading Claude's older one. Claude only —
  Codex and Cursor have no session name of their own, and Grok's (`/rename`) has no hook or flag
  that reaches it from outside.
- **A Claude session's row names the model it is on.** Switch with `/model` inside Claude Code and
  the row follows within a second (`claude opus` → `claude fable`, `[1m]` kept for the 1M context
  window). Claude fires no hook for that either; it writes `Set model to …` into the transcript at
  once, and a `model` line naming the exact id with each session's first prompt. The DAEMON checks the
  size of every live session's transcript each second and reads only what was appended since. The
  new model is what the row stores, so a restart or resume comes back on it and `orion spawn`
  inherits it. A session launched on the default model gets its model named after the first prompt.
  Claude only — on every Claude account, the default one and each you added — never a custom
  harness's; a row on an exact id (a Bedrock id from `claude_models`) keeps it while Claude stays in
  that family.
- **Rows show what they were last asked.** The `prompt` field of the `UserPromptSubmit` payload —
  which every hooked harness sends — is condensed to one line in the hook receiver, kept on the AGENT
  row (the newest ten, in SQLite), and the newest is drawn on the session's grid row.
  Pure capture: nothing is injected into the
  model's context and no extra turn runs. See [Sessions](sessions.md#recent-prompts).
- **The header counts what is waiting on the repo.** The GRID's header says
  `3 prs` for the
  selected project, the count muted, a count being a fact rather than a status — the open
  pull requests the OPEN PRS sweep already keeps warm for every project (drafts left out while
  `hide_draft_prs` is on). Zero says nothing, and a narrow column
  drops the badge before the name. The count is a button: a click opens the PULL REQUESTS MODAL
  for that project, as `⌘U` does. See [Configuration](configuration.md#hand-edited).
- **Ask the agent for a worktree and it moves there.** Tell a Claude session "do this in a worktree" and
  it runs `orion worktree <name>` instead of its own `EnterWorktree` tool (whose checkouts land under
  `<repo>/.claude/worktrees/` on a `worktree-*` branch). orion creates the checkout in its usual
  `<repo-name>-worktrees/<branch>` spot — or takes the existing one for that branch — re-homes the
  session's row under it at once, and the moment that turn ends restarts the CLI resumed inside the
  worktree, opening with a note saying where it now runs, so the conversation carries on there without
  you typing anything. Claude learns the rule from a short `--append-system-prompt` orion passes at
  spawn, plus a `Bash(orion worktree:*)` permission so the command never prompts, and Grok Build gets
  it through `--rules`. Codex, Cursor and OpenCode have no system-prompt flag to learn
  the rule from, but run the same command when you ask. Codex then reopens on the same note —
  `codex resume <id> --cd <worktree> "<note>"`, the `--cd` because Codex otherwise reopens a resumed
  session in the directory its transcript recorded, the old checkout. Cursor and OpenCode resume silent
  and wait for your next prompt (`opencode --session <id> --prompt "<note>"` loads the session but never
  submits the note). The restart is the only way there: an agent CLI can't `cd` out of the
  directory it was started in.
- **Ask the agent for another session and it starts one.** Tell a Claude session "start a new orion
  session that fixes the login redirect" and it runs `orion spawn "<task>"`: the daemon starts a second
  agent beside it — same worktree, same harness, model and effort unless `--kind claude|codex|cursor|grok|opencode`
  names another — opening on that task as its first prompt, so it is working before you look. The new
  row appears on the grid on its own (default name, so it titles itself), and the session you
  asked from is untouched: no restart, no focus change. Claude learns this from the same appended system
  prompt as the worktree rule, plus a `Bash(orion spawn:*)` permission.
- **Ask the agent to show you a file and it opens in orion.** Say "open it" or "show me the examples"
  and the session runs `orion open <file>…`; every TUI attached to the daemon raises its file tabs on
  them — a modal with one tab per file, the focused one previewed with syntax highlighting (a
  markdown file as a rendered page), `Enter`
  editing it in place, and a `file:42` opening its tab at that line (the CLI sends each file's line
  beside it) — so the agent puts the file in front of you instead of pasting it into the
  reply. Only when you ask: the appended prompt forbids opening anything unprompted, so an agent that
  wants you to look at its work names the path and waits. And text only: the CLI resolves the paths
  against the session's own directory and refuses a path that isn't there or isn't a text file (a NUL
  byte in its first 8 KiB, git's own test — a terminal has nothing to show for a PNG); the daemon only
  checks the caller is a known session and passes the agent's checkout along as the editor's working
  directory. Same appended prompt, plus a `Bash(orion open:*)` permission.
- **Everything persists in SQLite** (`~/Library/Application Support/dev.orion.orion/orion.db`):
  projects, worktrees, agents (with kind + CLI session ids), links, and your last selection.
- **Sessions warm up, then get reaped.** The daemon pre-boots a worktree's dead sessions while your
  selection rests on it, so attaching
  lands on a booted screen instead of a booting shell. To bound what that costs, idle PTYs in worktrees
  no client is watching are killed after `session_idle_timeout` (5m by default) — working agents, ones
  waiting on you, ones whose backgrounded tool call is still running (Claude's `run_in_background`
  Bash or Monitor, a Codex shell command; the clock restarts when it ends), and terminals with a
  command running are all spared, and a reaped agent revives on the next attach with its
  conversation resumed. Until then its row's STATUS DOT is gray,
  whatever its last status was — a cold session shows what it last did, not what it is doing. The
  IDLE REAPER's check is a 15 s sweep (`ORION_IDLE_REAP_MS`), so the real
  latency is the timeout plus up to 15 s more; `session_idle_timeout` also takes `"off"`, which
  switches reaping off entirely.

## Pull requests

orion finds the pull request on each branch with `gh` and shows it, `#42`, at the right end of the
band's rule, where it stays once it is merged or closed, badged `merged` or `closed` (an open one is
badged `ready` — ready for review, the state and nothing more — and a draft is dimmed and badged `draft`;
an open, ready one GitHub says cannot merge, its branch conflicting with the base or a check failing,
is red end to end and badged `conflicts` or `failing` instead, the PULL REQUEST PAGE saying the
conflict beside the state and marking a failed check on its Checks tab. A cancelled check is no
failure: it is drawn dim with `⊘`, and a pull request whose only trouble is cancelled checks reads a
muted `cancelled`, neither green nor red. A check's newest run stands for it, and one still queued
or running is newer than any that finished, so a workflow started again on the same commit hides the
run it cancelled. A draft stays dimmed and
badged `draft` whatever GitHub says, since it isn't asking anyone yet: its page's border reads
`○ Draft · conflicts`, and the PR fixer leaves it alone until it is marked ready, except a draft the
bug fixer or feature builder opened, whose failing checks it fixes at once),
for as long as the checkout does — a worktree whose PR has shipped is the one
you are about to archive or delete, and the PR is what you check first. A merged one also takes over the
checkout's band: purple dot and purple branch name, so the checkout to
delete stands out from across the room (a session still running or asking there keeps the band as it was —
that is not a checkout to pull out from under it). The name sweeps once, for about five seconds after
orion sees the merge land, then holds still in solid purple — nothing about a landed
checkout is live, so it says so once; one found already merged (last run's cache, a first lookup) never
sweeps, and a merged checkout left lying around costs an idle orion no repaints. The same merge seen
to land ticks the todos the checkout's sessions were sent at (see [Todos](sessions.md#todos)). Jump to it with
`⌘K` and the pane reads the pull request as its [page](keys.md#the-pull-request-page) — description and
conversation, changes, commits, checks and reviews in tabs, one `gh pr view` for all of them — exactly
as the PULL REQUESTS MODAL does (whose list moves a pull request to its **Merged** section on merge — the last 7 days'
merges, under the open rows — and one closed without merging to its **Closed** section, the last 30
days' — and which `hide_draft_prs` never thins — the
modal lists drafts too); `⌘E` shows its diff. The page's WORK BLOCK (`pr_work`), under its first
line, is drawn from what orion already holds and asks for nothing: the `autofix-<n>` on the head
branch from the tree (or, with none, the page's failing checks and the conflict check's files), the
issues on the branch's link in `linear-links.json` and those the project's Linear list has the pull
request attached to, and the sessions in the project's checkouts of its head branch. The page's review threads — comments on lines — come
from one GraphQL query asked beside `gh pr view`, and the Reviews tab lists them by file; `Enter` there
(or `⌘⇧R` in the modal) opens the [PR review](keys.md#the-pr-review), where you comment on lines, reply,
resolve and submit a verdict. What you write is GitHub's own pending review, written through
`gh api graphql` as you go, so nothing of it lives in orion: leave mid-review and it is there next
time, here or on github.com.

This is the one part of orion the TUI asks for itself rather than the DAEMON: every `gh pr view`,
open-list query (`gh api graphql`) — is spawned by the client, which is why the lookups stop the moment you
quit, and why a machine with no `gh` — or one that is unauthenticated, or pointed at a checkout with no
remote — just shows no rows instead of an error. Every one of them goes through THE RESOLVER
(`orion-tui/src/sync/`), the one place that decides when a question is asked: it is read when it
comes on screen and its last answer is older than its freshness — a project's open list as you
switch to it, at a minute; a checkout's own pull request, for a branch no open list has, at five
(never the ROOT WORKTREE or a base branch, which have none) — when the window takes focus back, and
on `⌘R`. A list on screen for an hour is asked once. Only the thing you are in keeps a beat, while the
window is focused and you are not away: the PULL REQUESTS MODAL's list every minute, the page a cursor
rests on every 30 s while its checks run. One fetch per question runs at a time, whoever asks — the
sidebar and the modal share one — and a refresh asked meanwhile (`⌘R`, a merge, a comment) runs once
more as soon as it lands rather than being dropped; each is abandoned after 20 s. A failure backs off,
doubling, and only `⌘R` cuts that short; a rate limit pauses every GitHub question until GitHub says
it resets, `⌘R` included, and the modal says `GitHub limit, back at 22:11`. A merge seen anywhere
makes its project's list, its tails and its page stale at once, so the checkout turns purple seconds
after it. With nobody looking, the only GitHub read is the automations': one search for your own
open pull requests across every repo while the PR fixer or the factory is on (see
[What orion fetches, and when](configuration.md#what-orion-fetches-and-when)).

The open list is one GraphQL query per project rather than `gh pr list`, because a row's checks need
only GitHub's own verdict on them — the pass / fail / pending the pull request page shows — and `gh pr
list` asks for every check on every pull request instead, which on a busy repo times out every time. A
lookup that fails keeps the last list that worked on screen, and the PULL REQUESTS MODAL says
`couldn't refresh` under its filter until an answer lands. The same query brings the modal's
**Merged** section: the merged pull requests most recently touched — name, author and merge
time, no checks — cut to the ones merged in the last 7 days (`pull_request::MERGED_DAYS`). It is
the first page of them, the 100 most recently touched, which is where every new merge lands. Its
**Closed** section rides along the same way: the 50 closed-unmerged pull requests most recently
touched, cut to the last 30 days (`pull_request::CLOSED_DAYS`), each with the base it was on, whether
that base still exists, and the last few `BaseRefDeletedEvent` / `ClosedEvent` items of its timeline
— which is how a row says `its base feat was deleted` (GitHub closes a pull request whose base
branch goes) or `closed by sam`.

The new pull request form's **Promote** mode works out what a `dev → main` promotion carries from
two answers: GitHub's merged pull requests into `dev` (the 100 most recently touched, each with its
merge commit) and git's `origin/main..origin/dev`, read locally after the form's fetch. A pull request
goes out when its merge commit is in that range — exactly what the promotion's diff will hold,
however `main` last moved (a promotion merged, a fast-forward, a hotfix straight onto `main`); git
unable to say, it falls back to the ones merged after `main`'s tip was committed. Its Linear issues
are the ones Linear has it attached to, then any its title or head branch names (`rip-412-…`) of a
team orion's Linear list knows. A promotion already open is one `gh pr list --head dev --base main`.

The **Edit pull request** form (`⌘;`) asks GitHub once as it opens — one GraphQL query for the pull
request as it stands (its labels, requested reviewers, assignees, whether its base and head branches
still exist) and what the repo offers (its labels, the people it can assign) — and starts every
field on what the row already knew, each taking GitHub's word when it lands unless it was changed
meanwhile. Enter sends only the difference, in the order GitHub allows: a closed pull request can't
be retargeted and one whose base branch was deleted can't be reopened, so a reopen goes first, a
deleted base (or head) branch put back first at the commit it last pointed at
(`POST git/refs`), then `gh pr edit` with every change as flags, then `gh pr ready`, then `gh pr
close` and the branch's delete. A base put back only to reopen on is deleted again once the pull
request has moved off it and nothing open is based on it.

The open list, the failing-checks recheck, a checkout's own lookup and the page the cursor rests on
all say where the same pull request stands, on their own beats, and land in whatever order the
network gives. So none of them is drawn directly: each answer goes into one store of what is known
about every pull request, each fact stamped with when its answer was *asked*, and every surface — the
modal's rows and page, the preview, the band, its rows, the footer, the palette, Linear's work column,
the merge form and the PR fixer — draws from that store. The newest-asked answer wins, so a slow list asked
before a page can't undo what the page said; an answer that doesn't know (GitHub's `mergeable:
UNKNOWN` right after a push, a recheck cut short) never replaces one that does; and the cache from the
last launch loses to any live answer, the page saying `cached` beside its state until one lands. Linear's
list and the git counts on the bands keep their answers by the same rules. Linear's lists are kept on
disk the same way (`linear-cache/issues.json`), and each project's is asked for as the project is
selected, so `⌘L` opens on what was last read while the ask runs underneath.

## Automations

An automation starts its sessions the way you do — the same create request to the DAEMON, in a
fresh or the pull request's own checkout — with one more field: `automation`, its id (`pr_fixer`,
`bug_fixer` …). The DAEMON keeps it on the session's row (`agents.automation`), so the tag survives
restarts and resumes, and every client reads it off the session: the grid puts the automation's
name ahead of what the row runs on, Needs you uses it as the card's kind, and a phone message names
it on its context line.

The TUI runs the automations: each one's runner looks for work on the git tick, and none starts a
session while `automations.max_running` tagged sessions are at work — one waiting on you holds no
place — and creates
still on their way to the DAEMON count too, so one tick can't overshoot. The PR fixer reads the same
open-PR lists and pull request bodies as the grid, so it asks `gh` for nothing of its own beyond a
watched pull request's body. Every runner's prompt is its preset's text with the task at `{task}`,
then `Extra steer: …` when the automation has one.

## Knowledge

Knowledge runs only for the projects with **Learn from merged PRs** on, a row of each project in
Settings › Projects (`projects.<repo>.knowledge`). It is off for a new project, and on for one
whose checkout already holds `.orion/decisions/harvested/`, until switched. Off, nothing of what
follows runs for that project: no harvest at merge, rule review, push, merge, staleness pass or
promotion, and a harvest queued before it went off is dropped. The pages a repo already has are
still read into agents' prompts.

When a pull request merges, orion harvests the rules that would change what an agent does on a
different ticket — only what an agent sent to fix a small bug, reading the code it touches, would
still get wrong, because the reason lies in another area, path or surface, or the outside world: a
hazard or invariant (data, security, permissions, the boundary between spaces, spend, one part's
timing undoing another's), an architecture or reuse rule you set or corrected (go through the
registry, one source of truth, fix the shared component rather than fork a copy), behaviour that must
match on every path or surface, a product principle or word that spans features, a guard that work
elsewhere would undo, and a limit of the outside world. It writes the lesson behind your correction,
not the ticket's spec, and at most five a pull request — usually none. How one feature behaves (its
code says that), what any competent engineer does anyway (a same-site redirect check), one
component's look, bug facts, shapes the types enforce, one-off calls, scope limits ("only these
five") and anything the agent docs already say are never recorded, and the check against the code
drops an entry that adds nothing to it. How agents work in the repo (its
tooling, scripts, local stack, tests, CI and workflow) is never harvested either: that belongs in the
repo's own hand-written agent docs. An entry of that kind is dropped, whether a harvest
or a factory session's note offers it (`orion knowledge note` refuses it), and an older harvest's —
the engineering stream, and the `engineering-tooling` and `testing-and-ci` areas — comes out the next
time orion writes the pages, or at once with `orion knowledge backfill` (its first commit, even with
nothing new to harvest): off `entries.jsonl` and its pages, a page left with no rule removed, and
a retired area's product rules moved to the nearest product area. Two ways:

- **A pull request a person built** is one Opus call: the PR's thread and the condensed transcripts
  of the sessions that built it, read in a checkout of the merge with the knowledge branch's pages
  laid out in it. The call extracts the decisions you made, checks each against the merged code and
  returns the topic pages they go on. Code then holds every entry to your own words: a rule credited
  to you must quote you word for word or is marked an agent's call, and a one-off authorisation comes
  off the pages.
- **A factory pull request** whose session noted what it learned (`orion knowledge note`, the
  builder's last step, in the same shape as a harvest's entries and on the topics its prompt lists)
  isn't read again: its noted rules are held to your words the same way, then each topic they touch
  is checked against the merged code and merged by one call.

Once a week each topic's rules are checked again, but only when its files changed, and only by one
person's orion. When each topic was last checked, and at which base commit, is kept in the repo
(`checked.jsonl`), not on one machine. Once a day every orion on the project looks, using git alone:
it reads that file from the base and from everyone's open knowledge branch, and skips any topic
somebody checked in the last 7 days. For the rest it diffs the base since their last check and puts
the topics whose `applies_to` paths changed to the model, one call an area. A rule that no longer
holds moves to Replaced. The new dates go out on that person's knowledge branch straight away, so the
next orion to look finds nothing due. Two people only repeat a check if their orions look within the
same few minutes. Each step's model and effort is a setting (`knowledge.models`, see
[Configuration](configuration.md)): Opus for the harvest and the weekly check, Sonnet at low effort
for consolidating topics. Where it all lives:

- **In the repo, `.orion/decisions/`.** orion owns only `harvested/`: `index.md` (at most 40 lines),
  one `<area>/<topic>.md` page a topic, `entries.jsonl`, `checked.jsonl` and `lessons.jsonl` (what
  your rule reviews dropped or corrected, and why — the latest 40 go into every harvest's prompt, so
  it stops making the same mistake), each file starting with an
  `<!-- orion:harvested … -->` marker line. Every other file there is a decision record written by
  hand, in whatever layout the repo keeps them. orion never writes one (its writer refuses any path
  outside `harvested/`), gives them to the harvest's check as read-only context, and drops — or lists
  under Open questions — a harvested rule that contradicts one: a record always wins.
- **Proposed in a pull request, never pushed to the base.** orion keeps a private working clone per
  project, `<data_dir>/knowledge/<project id>/repo` — `git clone --shared` of the main checkout, its
  origin the same; not a linked worktree, which the DAEMON would adopt as a row. Each write fetches
  your branch, `orion/knowledge-<gh login>`, and rebases it on the project's base branch: the
  **Base branch** setting when this machine sets one, else origin's `dev`, else the branch most of the repo's last 30
  merged pull requests went into — so everyone's knowledge lands where the work does (`develop`, say, in
  a repo whose default is a release `main`) whether or not they set it — else origin's default. A
  knowledge pull request found open on another branch is moved to it. A rebase that conflicts is given up and the pages
  rebuilt from `entries.jsonl` on top of the base. The change is committed on this machine
  (`knowledge: harvest #<pr>`) and **pushed only when you sign off a rule review** — that branch
  alone, with `--force-with-lease` — so CI runs once a sign-off, never once a harvest. The sign-off
  opens its one pull request, or updates its body (the PRs harvested and the new or changed rules,
  each credited to who decided it), and marks it ready if an older orion left it a draft. A
  staleness check is one commit whenever it asked the model; with no rule waiting, what was
  committed since the last sign-off goes up on its own at 09:00. A backfill (`orion knowledge
  backfill`) still pushes as it goes, a commit a batch of 10, and its rules skip the review: you
  ran it.
- **Merged after your rule review.** At 09:00 — or the first time orion launches after — when a rule
  recorded before then is waiting, the RULE REVIEW opens over orion with every rule waiting (see
  [Sessions](sessions.md#rule-review)). Each starts kept; you untick the wrong ones, or note what's
  wrong: a kept rule with a note is rewritten to fit it (one model call a topic), a dropped one keeps
  the note as its reason, and every drop and note becomes a lesson. Esc puts it off, leaving a banner
  on the top row until you sign off; it opens again on every launch while rules wait. The sign-off
  vetoes the drops, applies the rewrites, pushes and opens the pull request; then orion merges it
  itself (`factory.knowledge_auto_merge`), by the repo's merge method: only while every rule on the
  branch is signed off, GitHub says it is mergeable, no check is failing (one still running waits
  for a later tick) and its head is the commit the sign-off pushed. It never forces or admin-merges.
  A conflict is rebuilt and pushed when nothing unsigned rode in, else it waits for the next review;
  a refusal is tried once more, then a card says why. After the merge the branch is put back on the
  new base with anything harvested since the sign-off rebased on top.
- **Promoted into the agent docs.** Once a week one Opus call reads the pages and the repo's
  `AGENTS.md` (else `CLAUDE.md`) and picks at most five rules that hold repo-wide — the kind every
  agent should always know — that the docs don't already say. The next rule review offers them
  under MOVE INTO THE AGENT DOCS. One you keep is added to the docs where it fits, by a call that may
  edit only Markdown outside `.orion/`, in a pull request of its own on `orion/agent-docs-<gh login>`,
  merged the same way; once it lands, the harvested copies are retired citing the doc, so each rule
  lives in one place. One you untick is never offered again.
- **Read from the session's checkout.** A builder's prompt carries the harvested index, the areas
  and topics it notes rules on, and lists the records' titles and paths, repo-relative, ending
  "Accepted records in .orion/decisions/ win over the harvested pages." — read from the commit its
  worktree is cut from, since the worktree doesn't exist yet when the prompt is written. `orion knowledge for <paths…>` reads the checkout it runs
  in. A harvest reaches agents once its pull request merges, not before.
- **Kept on this machine, `<data_dir>/knowledge/<project id>/`:** the condensed dossiers
  (`sources/<pr>.md`), the harvest queue, the review's state (what you signed off, the promotions
  waiting, the agent docs pull request) and your unfinished picks (`review-draft.json`), the cards'
  state, the commit each topic was last checked at, and the session snapshot; a factory session's notes wait in `<data_dir>/knowledge-notes/`
  until its pull request is harvested. None of it is committed. If the repo's `.gitignore` covers `.orion/decisions/`, nothing is harvested, and a card
  says so once.

Settings and key overrides live in [Configuration](configuration.md). The process model, the IPC CODEC and
the crate layout are covered in more depth in [ARCHITECTURE.md](../ARCHITECTURE.md).
