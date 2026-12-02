# Persistent browser profiles (sub-projects 1–3)

Sub-projects 1–3 of `2026-12-02-shared-browsers-design.md`: a clean stop, a
browser identity with its own disk layout, and ephemeral vs persistent profiles
with save baseline / reset / delete. Each phase lands on its own and leaves
`main` working. The one-browser-per-group model, the per-group pane host and the
CLI stay as they are; sharing browsers between groups is sub-project 4.

File and line references are to `main` at `00c33ea`.

## Phase 1 — Clean stop

### Problem

- Teardown sends SIGTERM to Chromium's process group, waits `TERM_GRACE`
  (300 ms, `src/browser.rs:64-69`), then SIGKILL. That is too short for Chromium
  to flush cookies, so a fresh login can be lost on app exit or close.
- `terminate_child` sleep-polls on the caller's thread (`src/browser.rs:654-696`),
  called from the GTK thread (`src/app.rs:3773`, `:2451`, `:5127`). Raising the
  grace there would freeze the UI.
- Chromium runs in its own process group without a parent-death signal
  (`src/browser.rs:505-515`). After an app crash it survives and holds
  `SingletonLock`, so a later start on that profile hands off to the orphan
  instead of opening in our pane.

### Design

- **Grace.** `STOP_GRACE = 3 s` replaces `TERM_GRACE`. Sequence: SIGTERM to the
  process group, wait until the group leader has exited or the grace has
  elapsed, then SIGKILL the group. No CDP `Browser.close` (there is no
  WebSocket client in the dependency tree; SIGTERM is Chromium's clean shutdown
  path).
- **Off the GTK thread.** A stop takes the `Browser` out of its slot first (the
  existing `take()` that distinguishes a deliberate close from a death,
  `src/app.rs:3756`), hands the child, the pane and the profile disposition to a
  worker thread, and the worker reports `Msg::BrowserStopped { browser, token }`.
  The pane widget is unparented on the GTK thread before the handoff and
  dropped there when the message arrives (GTK objects stay on the GTK thread;
  only the `Child`/pid goes to the worker).
- **App exit.** `shutdown_all` sends SIGTERM to every browser at once, waits one
  shared deadline (`STOP_GRACE`) for all of them, then SIGKILLs the rest. Exit
  is the one place that blocks, because the window is closing anyway.
- **Escalation as a pure decision.** `browsers::stop_step(elapsed, leader_exited)
  -> StopStep { Wait, Kill, Done }`, unit-tested; the worker only loops over it.
- **Orphan detection.** Before spawning on a profile, read
  `<profile>/SingletonLock` (a symlink to `<hostname>-<pid>`). If the hostname
  is ours and `/proc/<pid>` is a live process whose cmdline contains
  `--user-data-dir=<profile>`, SIGTERM its process group with the same grace,
  then spawn. A pure `browsers::lock_owner(link_target, hostname, proc_root,
  profile) -> Option<pid>` takes a fabricated `/proc` root in tests.

### Tests

- `stop_step` table: before grace not exited → Wait; exited → Done; past grace
  → Kill.
- `lock_owner`: other host, dead pid, live pid with a different profile, live
  pid with our profile, malformed link.

## Phase 2 — Browser identity and disk layout

### Problem

- Profiles live at `<state_dir>/browsers/<group-uuid>` (`src/browser.rs:780-782`)
  and the startup sweep deletes any entry whose name is not a live group uuid
  (`src/browser.rs:887-937`). Keying a profile by anything else in that
  directory would make an older binary delete it on a downgrade.
- `prune_empty_groups` removes `profile_dir(group.uuid)` and tears down the
  group's browser with `ProfileDisposition::Remove` (`src/app.rs:5114-5133`).
- `CdpReady` is keyed by the reusable group id (`src/app.rs:914`); a late
  message from a previous incarnation can be installed on a new one.

### Design

#### Registry

New pure module `src/browsers.rs`. In this phase it holds:

```rust
pub struct SavedBrowser {
    pub uuid: String,                // stable, names the profile directory
    pub name: String,                // display name; group name at creation
    pub origin_group: Option<String>,// group uuid; None = "no group"
    // phase 3 adds: persistent, has_baseline, running, port
}
```

- `SavedState` gains `browsers: Vec<SavedBrowser>`, `SavedGroup` gains
  `browser: Option<String>` (the browser uuid), both `#[serde(default)]`.
  Uuids are `String`, like the rest of the codebase.
- A group's browser is created on first `Alt-2` (as today) with a fresh uuid;
  the group references it.

#### Disk layout

```
<state_dir>/browser-profiles/<browser-uuid>/profile   Chromium --user-data-dir
<state_dir>/browser-profiles/<browser-uuid>/baseline  phase 3
```

- New root, so an older binary's sweep over `browsers/` never sees it. A
  downgrade loses access to migrated logins but does not delete them; upgrading
  again finds them.
- Directories are created with mode 0700 (today they end up 0755).
- `Browser::spawn` takes the browser uuid and derives the profile from it.
  `start_cdp_poll` uses `Browser::profile()` instead of rebuilding the path from
  the group uuid (`src/app.rs:3978-3979`).
- Seeding and `default_url` still apply only to a freshly created `profile`.

#### Migration (state first, idempotent)

A pure planner `browsers::plan_migration(state, old_entries, new_entries) ->
Vec<MigrationStep>` over the loaded state and directory listings of
`browsers/` and `browser-profiles/`. Steps for each group that has a directory
`browsers/<group-uuid>`:

1. If the group has no `browser`: create a `SavedBrowser` (fresh uuid, name =
   group name, origin = group), set `group.browser`, **write `state.json`**.
2. Create `browser-profiles/<browser-uuid>/` (0700) and rename
   `browsers/<group-uuid>` → `browser-profiles/<browser-uuid>/profile`. A rename
   within `state_dir`, no copy.

Re-running after a crash between 1 and 2 finds the entry and the old directory
and repeats step 2; after step 2 the old directory is gone and nothing is
planned. Migration runs before the sweep and before any browser is spawned.
Remaining entries under `browsers/` that belong to no group are left to the old
sweep rule, which still runs over `browsers/` until it is empty.

#### Sweep (guarded)

`browsers::plan_sweep(load_outcome, browsers, entries) -> Vec<PathBuf>`:

- The listing of `browser-profiles/` is taken once, before any spawn, and only
  that snapshot is swept (today the sweep races restore spawns,
  `src/app.rs:4049-4075`).
- An entry is removed if no `SavedBrowser` has its uuid. Leftover `*.tmp`
  directories inside a browser directory (phase 3) are removed too.
- **Stand-down.** If `state.json` was missing or corrupt (it then loads as
  defaults, `src/state.rs:396-404`) and `browser-profiles/` is not empty,
  nothing is swept. The load path reports which case occurred
  (`LoadOutcome { Loaded, Missing, Corrupt }`).
- **Never automatically:** an entry containing `baseline/` is not swept, even
  without a state entry. Only "Delete completely" removes it.
- Removal keeps today's mechanism (delete on a worker thread).

#### Disposition

`prune_empty_groups`, `CloseBrowser`, `BrowserDied` and `shutdown_all` no longer
delete directories themselves; they ask
`browsers::disposition(event, browser) -> Disposition { Keep, Remove }` and act
on it. `reclaimable_profiles` goes away. In this phase the outcomes equal
today's: close and group removal → Remove (directory and registry entry); death
and app exit → Keep.

#### Incarnation token

Every spawn gets a `token: u64`. `CdpReady`, `BrowserDied` and
`BrowserStopped` carry `(browser uuid, token)`; a message whose token is not the
browser's current one is dropped.

### Tests

- Migration planner: fresh install, old layout, crash after step 1, crash after
  step 2, group without a directory, directory without a group, already
  migrated.
- Sweep planner: unknown entry removed, known kept, `*.tmp` removed, entry with
  `baseline/` kept, stand-down on Missing/Corrupt with entries, no stand-down
  when the directory is empty.
- Disposition table for this phase.
- `state.rs`: round trip with `browsers` and `group.browser`; an old
  `state.json` without them loads.

## Phase 3 — Persistence

### User-visible behaviour

On the existing per-group browser tab (and the header menu):

- **Save baseline** (label "Update baseline" once one exists).
- **Reset to baseline…** — only with a baseline, with confirmation.
- **Delete completely…** — with confirmation.
- A lock icon on the browser tab of a persistent browser.

| Event | Ephemeral | Persistent |
|---|---|---|
| Close browser (tab close / menu) | stopped, profile deleted, entry removed | stopped, profile kept, `running = false`; `Alt-2` restarts it |
| Chromium dies | profile deleted, entry removed | profile kept, `running = false` |
| App exit | profile deleted at next start (sweep) | profile kept, `running` unchanged |
| App start | gone; a group whose browser was ephemeral and wanted open gets a fresh one | restarted if `running`, with its continuing profile |
| Group removed (prune) | stopped, deleted | stopped, kept, `origin_group = None`, `group.browser` dropped with the group |
| Save baseline | becomes persistent | baseline replaced |
| Reset to baseline | — | profile replaced by a copy of the baseline |
| Delete completely | as close | stopped, profile + baseline + entry deleted |

- A persistent browser always restarts from its continuing profile (history,
  open pages, cookies refreshed since the baseline). Only Reset goes back.
- Migrated browsers (phase 2) become **persistent without a baseline**: today
  their profiles already survive restarts, and no startup copy is needed. Reset
  is disabled until the user saves one.
- A group whose persistent browser was removed by "Delete completely" gets a new
  ephemeral one on the next `Alt-2`.
- A persistent browser whose group was pruned has no group to show it until
  sub-project 4 adds the `+` menu; it stays on disk, untouched by the sweep.
- An ephemeral browser that dies loses its profile. This reverses the rule of
  `2026-07-24-browser-pane-design.md` that an unexpected exit keeps the profile
  (and the test at `src/app.rs:8165`).

### State

`SavedBrowser` gains:

- `persistent: bool`
- `has_baseline: bool` — set only after the baseline rename succeeded.
- `running: bool` — the user's desired state: set by start, cleared by a close
  or a death of a persistent browser, **not** touched by `shutdown_all`
  (state is saved again after shutdown, `src/app.rs:2475`; recording the
  shutdown would clear it for everything).
- `binary: Option<String>` — the Chromium binary the profile was created
  with (see copy rules).
- `port: Option<u16>` — see below. Not persisted.

Ephemeral browsers are written to `state.json` too, so a crash leaves a
consistent record: on start, every non-persistent entry is dropped before the
sweep plan, and the sweep removes its directory. Dangling `group.browser`
references (to a dropped or deleted browser) are cleared in the same pure
repair step, for every group, not only those with `browser_open`.

`browser_open` keeps its current meaning ("group has a browser or wants one at
start", `src/app.rs:2781`, `:6366`); pane visibility stays the unsaved
`panes_visible`.

### Lifecycle state machine

Pure, in `src/browsers.rs`, one per browser:

```
Stopped ──start──▶ Starting(token) ──CdpReady(token)──▶ Ready(token, endpoint)
   ▲                    │ died(token)                      │ died(token)
   │                    ▼                                  ▼
   └──────────────── (dispose per table) ◀─────────────────┘
Ready/Starting ──close|save|reset|delete──▶ Stopping(token, after)
Stopping ──BrowserStopped(token)──▶ after ∈ { Dispose, Copy(op) }
Copying(op) ──CopyDone(ok|err)──▶ Starting(new token)   (save/reset restart)
                                ▶ Stopped               (app quitting)
```

- `died(token)` is honoured only in `Starting`/`Ready` with the current token.
  A process that exits while `Stopping` is the expected outcome, not a death,
  so the 2 s death poll (`src/app.rs:4003-4040`) cannot turn a deliberate stop
  into "ephemeral profile deleted" in the middle of a save.
- `start` in `Stopping`/`Copying` is a no-op: save and reset always restart
  afterwards, close and delete end in `Stopped` and a later `Alt-2` starts
  normally. `Alt-2`, the CLI's `OpenBrowser` and the restore path all go through
  `start`, so none can spawn into a half-copied profile.
- Close / delete requested while `Copying`: recorded as the follow-up and
  applied when the copy finishes.
- The state machine returns effects (spawn, signal, copy, delete, save state);
  `src/app.rs` executes them.

### Save baseline / reset

Both run in `Copying`, i.e. after a clean stop (phase 1), on a worker thread:

1. Copy `profile` → `baseline.tmp` (reset: `baseline` → `profile.tmp`).
2. Rename the old target to `<target>.old`, rename `.tmp` → target, delete
   `.old`.
3. Report `CopyDone`. On success: save sets `persistent = true,
   has_baseline = true`; state is written.
4. Restart (new token), Chromium restores its pages (`--restore-last-session`
   is already passed on every launch, `src/browser.rs:309`).

On failure (e.g. disk full) the `.tmp` is removed, the previous target is
untouched, Chromium restarts anyway and a toast names the error. A quit while
copying ends the process; the leftover `.tmp`/`.old` is cleaned by the sweep,
and because the target is replaced by rename, either the old or the new version
is intact (on start, an existing `.old` without a target is renamed back).

**Copy rules** (`browsers::copy_profile(from, to)`, tested on a fixture):

- Never follow symlinks; skip `SingletonLock`, `SingletonCookie`,
  `SingletonSocket` and `DevToolsActivePort`.
- Skip regenerable caches: `Cache`, `Code Cache`, `GPUCache`, `GrShaderCache`,
  `GraphiteDawnCache`, `ShaderCache`, `DawnGraphiteCache`, `DawnWebGPUCache`,
  `component_crx_cache`, `extensions_crx_cache` (a `const` list).
- Keep file modes; create directories 0700.

The copy keeps cookies in Chromium's encrypted form; they decrypt again because
the binary and its keyring key are the same. `resolve_binary` can pick
`chromium` or `google-chrome` (`src/browser.rs:850-870`), which use different
keyring keys; a baseline made with one does not decrypt in the other. The
binary in use is recorded on the browser and a mismatch at start is reported in
a toast (logins will be missing), not repaired.

### Stable CDP port

Save and reset restart Chromium, and `--remote-debugging-port=0`
(`src/browser.rs:322`) would give it a new port, breaking running agents whose
`KABELSALAT_CDP` was set earlier (`tmux set-environment` only reaches later
processes). So a browser keeps its port for the app session: the first start
uses `0` and records the port read from `DevToolsActivePort`; later starts pass
that port explicitly. If Chromium fails to bind it (it writes no
`DevToolsActivePort` within the existing poll timeout), the next attempt falls
back to `0` and the env is rewritten as today.

### Tests

- State machine: every transition in the diagram, stale tokens dropped, death
  while `Stopping` ignored, start while `Copying` a no-op, close during copy
  applied afterwards, quit during copy.
- Disposition table for phase 3 (both kinds, every event).
- Repair: non-persistent entries dropped, dangling group references cleared.
- `copy_profile` on a fixture with dangling `Singleton*` symlinks, a cache
  directory, nested files and modes.
- Baseline swap: success, failure leaves the old target, `.old` recovery.
- `state.rs`: round trip of the new fields; `port` is not serialized.

## Documentation (with phase 3)

- `skills/kabelsalat/SKILL.md`, browser section: the browser is ephemeral unless
  the user saved a baseline; an agent cannot save one and asks the user to log
  in and choose "Save baseline" when a workflow needs a lasting login; the
  endpoint is stable across save/reset within a session; a persistent,
  logged-in profile is reachable by any local process through the
  unauthenticated CDP endpoint.
- `README.md`: the three actions; "Close browser" deletes the profile only of an
  ephemeral browser.
- `CLAUDE.md`: `src/browsers.rs` in the lists of pure, unit-tested modules;
  runtime fact for `browser-profiles/`.
- `2026-07-24-browser-pane-design.md`: note pointing here for the changed
  death rule and profile location.

## Out of scope here

Everything listed under sub-projects 4 and 5 in the overview: sharing browsers
between groups, the global pane host, the `+` menu, naming beyond the group
name, `kabelsalat browser <name>` / `list`, env fan-out across groups.
