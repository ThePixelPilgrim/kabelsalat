# Persistent browser profiles (sub-projects 1–3)

Sub-projects 1–3 of `2026-12-02-shared-browsers-design.md`: a clean stop, a
browser identity with its own disk layout, and ephemeral vs persistent profiles
with save baseline / reset / delete. Each phase lands on its own and leaves
`main` working. The one-browser-per-group model, the per-group pane host and the
CLI stay as they are; sharing browsers between groups is sub-project 4.

File and line references are to `main` at `00c33ea` (verified 2026-12-03).

## Principles

- **Nothing automatic ever deletes a persistent profile.** Only the user's
  "Delete completely" does. Corrupt or missing `state.json`, a downgrade, a
  crash mid-migration or mid-copy must leave every persistent profile on disk.
- **The browser directory is its own source of truth.** Each browser directory
  carries a `meta.json`; the sweep reads it, not `state.json`. `state.json` only
  says which group shows which browser.
- **Illegal states are unrepresentable**, and every match over the lifecycle
  types is exhaustive without catch-all arms (phase 3, "Enforcing
  exhaustiveness").

## Phase 1 — Clean stop

### Problem

- Teardown sends SIGTERM to Chromium's process group, waits `TERM_GRACE`
  (300 ms, `src/browser.rs:64-69`), then SIGKILL. That is too short for Chromium
  to flush cookies, so a fresh login can be lost on app exit or close.
- The wait sleep-polls on the caller's thread, and every caller is the GTK
  thread: `terminate_child` (`src/browser.rs:654-696`) from a close
  (`src/app.rs:3773`) and from `Drop` (`src/browser.rs:639-646` → `teardown`,
  `:436-441`); `terminate_children` (`src/browser.rs:567`) via `shutdown_all`
  from app exit (`src/app.rs:2451`) and from `prune_empty_groups`
  (`src/app.rs:5127-5133`). Raising the grace there would freeze the UI.
- Chromium runs in its own process group without a parent-death signal
  (`src/browser.rs:505-515`). After an app crash it survives and holds
  `SingletonLock`, so a later start on that profile hands off to the orphan
  instead of opening in our pane.

### Design

- **Grace.** `BROWSER_STOP_GRACE = 3 s` replaces `TERM_GRACE` (`android.rs`
  already has a `STOP_GRACE`, `src/android.rs:244`). Sequence: SIGTERM to the
  process group, wait until the group leader has exited or the grace has
  elapsed, then SIGKILL the group. No CDP `Browser.close`: there is no
  WebSocket client in the dependency tree, and SIGTERM is Chromium's clean
  shutdown path.
- **Taking a browser apart.** `Browser` has a `Drop` impl, so fields cannot be
  moved out of it. It gets `fn into_parts(self) -> BrowserParts { pane:
  WaylandPane, child: Child, profile: PathBuf }` (implemented with
  `ManuallyDrop`), the only way to stop a browser.
- **Off the GTK thread.** Close and prune call `into_parts`, unparent the pane
  and keep it in an app-side map keyed by `(browser uuid, token)`, and hand only
  the `Child` to a stop worker. The worker reports `Msg::BrowserStopped { uuid,
  token }` (both plain data, `Msg` stays `Send`); on arrival the pane is
  `close()`d and dropped on the GTK thread. The pane's compositor runs on its
  own thread (klamottenkiste v0.2.1), so keeping it alive unparented during the
  stop is safe.
- **`Drop` never blocks.** A `Browser` dropped without `into_parts` (a bug or a
  panic path) SIGKILLs its process group and returns; debug builds assert that
  this does not happen.
- **Pid registry.** Every live Chromium pid (process group) is in an
  `Arc<Mutex<…>>` registry shared with the stop workers; a worker removes its
  entry when the leader has exited. App exit uses it to reach children a worker
  is still waiting for.
- **App exit.** `shutdown` sends SIGTERM to every pid in the registry, waits
  one shared deadline (`BROWSER_STOP_GRACE`), then SIGKILLs the rest. Exit is
  the one place that blocks (the window is closing anyway); quitting can take
  up to the grace plus the bounded cleanup of phase 3.
- **Escalation as a pure decision.** `browsers::stop_step(elapsed,
  leader_exited) -> StopStep { Wait, Kill, Done }`; workers and exit loop over
  it.
- **Orphan detection.** Before spawning on a profile (and, in phase 2, before
  migrating a directory), read `<profile>/SingletonLock`, a symlink to
  `<hostname>-<pid>`. If the hostname is ours and `/proc/<pid>` is a live
  process whose cmdline contains `--user-data-dir=<profile>` for this profile's
  current or pre-migration path, SIGTERM its process group with the same grace,
  then continue. Pure `browsers::lock_owner(link_target, hostname, proc_root,
  profile_paths) -> Option<Pid>` over a fabricated `/proc` root in tests.

### Tests

- `stop_step`: before the grace and not exited → Wait; exited → Done; past the
  grace → Kill.
- `lock_owner`: other host, dead pid, live pid with a different profile, live
  pid with our current path, live pid with the pre-migration path, malformed
  link.

## Phase 2 — Browser identity and disk layout

### Problem

- Profiles live at `<state_dir>/browsers/<group-uuid>` (`src/browser.rs:780-782`)
  and the startup sweep deletes any entry whose name is not a live group uuid
  (`src/browser.rs:887-937`). A corrupt `state.json` (which loads as defaults,
  `src/state.rs:372-395`) or a downgrade therefore deletes profiles.
- `prune_empty_groups` removes `profile_dir(group.uuid)` and the group's browser
  with `ProfileDisposition::Remove` (`src/app.rs:5114-5133`).
- `CdpReady` is keyed by the reusable group id (`src/app.rs:914`); a late
  message from a previous incarnation can be installed on a new one.

### Design

#### Disk layout and `meta.json`

```
<state_dir>/browser-profiles/<browser-uuid>/meta.json   identity, written first
<state_dir>/browser-profiles/<browser-uuid>/profile/    Chromium --user-data-dir
<state_dir>/browser-profiles/<browser-uuid>/baseline/   phase 3
```

```rust
pub struct BrowserMeta {
    pub uuid: String,
    pub name: String,                  // group name at creation
    pub origin_group: Option<String>,  // group uuid; None = "no group"
    pub binary: Option<String>,        // phase 3
    pub migrated_from: Option<String>, // old group uuid, for idempotent migration
    #[serde(default)]
    pub persistence: Option<PersistenceMeta>, // phase 3; None = written by phase 2
}
```

- `meta.json` is written atomically (temp file + rename) **before** the
  `profile/` directory is created, so a browser directory without a readable
  `meta.json` was not created by this code; it is left alone and reported.
- Directories are created with mode 0700 (today they end up 0755).
- A new root: an older binary never looks into `browser-profiles/`.
- `SavedGroup` gains `browser: Option<String>` (browser uuid,
  `#[serde(default)]`). `state.json` holds no browser list.
- `Browser::spawn` takes the browser uuid and derives the profile from it;
  `start_cdp_poll` uses `Browser::profile()` instead of rebuilding the path from
  the group uuid (`src/app.rs:3978-3979`). Seeding and `default_url` still apply
  only to a freshly created `profile/`.
- `mod browsers` is registered in `src/lib.rs`.

#### Registry

The pure module `src/browsers.rs` holds the registry built from the `meta.json`
files (read at start-up next to `state.json`, small files) and the planners
below. The app keeps it in memory and writes a browser's `meta.json` whenever
its identity changes.

#### Migration (meta first, idempotent, nothing deleted)

Pure planner `browsers::plan_migration(groups, old_entries, new_metas) ->
Vec<MigrationStep>`. **Every** directory under `browsers/` (except
`.trash-*`) is migrated, with or without a group: directories without a group
become browsers with `origin_group = None` instead of being swept.

1. Orphan detection (phase 1) on the old path.
2. If no `meta.json` has `migrated_from = <dir name>`: create
   `browser-profiles/<new uuid>/` (0700) and write its `meta.json` (name = group
   name or the directory name, origin = group if it exists).
3. Set `group.browser` for every group that got a browser and write
   `state.json` **once** for the whole batch. If the write fails, stop: no
   rename happens, the next start re-plans from the metas.
4. Rename `browsers/<dir>` → `browser-profiles/<uuid>/profile`. A rename within
   `state_dir`; on `EXDEV` (the old root is a symlink to another filesystem) the
   directory is left in place, the app shows a notice, and the next start
   retries.

Replays after a crash at any point find the meta via `migrated_from` and
continue with the missing steps. `browsers/.trash-*` entries are deleted as
today. Once `browsers/` is empty the old sweep has nothing to do and is
removed with this phase.

**Downgrade.** An older binary never sees `browser-profiles/`; it starts fresh
per-group profiles under `browsers/` and drops `group.browser` from
`state.json`. Re-upgrading migrates those new directories as further browsers
and re-links each group to its newest one; the earlier browsers stay on disk
with their origin group in `meta.json`. Nothing is lost, the user may see
duplicates (sub-project 4 lists them).

#### Sweep

`browsers::plan_sweep(entries_with_meta) -> Vec<PathBuf>` over a listing of
`browser-profiles/` taken once, before any spawn:

- removes `.trash-*` entries first (a trash entry may contain `baseline/`; the
  trash rule wins);
- removes `*.tmp` directories inside a browser directory and recovers `.old`
  (see phase 3, "Save baseline / reset");
- in phase 2 removes **no** browser directory. Close and prune delete their
  browser's directory directly, as today, through the trash rename. A crash
  between a close and its deletion leaves a directory with meta behind; that is
  accepted (rare, and never data loss);
- in phase 3 additionally removes a browser directory whose meta says
  `Ephemeral`; nothing else.

The sweep no longer depends on `state.json`, so a corrupt or missing state file
cannot cause deletions. `profile_sweep_allowed` and `reclaimable_profiles` are
removed.

#### Incarnation token

Every spawn gets a `Token`. `CdpReady`, `BrowserDied` and `BrowserStopped`
carry `(browser uuid, token)`; a message whose token is not the browser's
current one is dropped. Phase 3 moves this check into the state machine.

### Tests

- Migration planner: fresh install, old layout with groups, directory without
  group, crash after the meta write, crash after the state write, failed state
  write, `EXDEV`, already migrated, `.trash-*` in the old root, downgrade
  re-upgrade (old meta with `migrated_from`, new directory for the same group).
- Sweep planner: trash with `baseline/` removed, `*.tmp` removed, directory
  without meta kept, phase-2 directories kept.
- `meta.json` round trip; `state.rs` round trip with `group.browser`; an old
  `state.json` without it loads.

## Phase 3 — Persistence

### User-visible behaviour

In a context menu on the browser tab (right click) and in the existing header
menu, both offering the same entries:

- **Save baseline** — no confirmation the first time; once a baseline exists
  the label is "Update baseline…" and it asks for confirmation, because the old
  baseline is replaced and cannot be restored (no previous baseline is kept).
- **Reset to baseline…** — only with a baseline, with confirmation.
- **Delete completely…** — with confirmation.
- A lock icon on the browser tab of a persistent browser.

All three work on a running and on a stopped persistent browser. On a running
one they stop it, act, and (save, reset) start it again; on a stopped one it
stays stopped.

| Situation | Ephemeral | Persistent |
|---|---|---|
| Close browser | stopped, profile deleted | stopped, profile kept; `Alt-2` restarts it |
| Chromium dies | profile deleted | profile kept, stopped |
| App exit | profile deleted during shutdown (bounded, see below) | kept |
| App start | gone; a group whose browser ran gets a fresh one | restarted if its group's browser ran, with its continuing profile |
| Group removed (prune) | stopped, deleted | stopped, kept, `origin_group = None` |
| Save baseline | becomes persistent | baseline replaced |
| Reset to baseline | — | profile replaced by a copy of the baseline |
| Delete completely | as close | stopped, profile + baseline + meta deleted |

- A persistent browser always restarts from its continuing profile (history,
  open pages, cookies refreshed since the baseline). Only Reset goes back.
- Browsers from phase 2 (`persistence: None` in their meta, including all
  migrated ones) are **persistent without a baseline**: their profiles already
  survive restarts today, and no startup copy is needed. Reset is disabled
  until the user saves one.
- A group whose browser was deleted gets a new ephemeral one on the next
  `Alt-2`.
- A persistent browser whose group was pruned has no group to show it until
  sub-project 4 adds the `+` menu; it stays on disk. Accepted for the interim:
  phases 1–3 offer no UI to start or delete it.
- An ephemeral browser that dies loses its profile. This reverses today's rule
  that an unexpected exit keeps the profile (`src/app.rs:1945-1947`).
- **App exit cleanup is bounded.** After the processes have exited, every
  ephemeral profile is renamed to `.trash-*` immediately (cheap, the profile is
  gone from its path), then deleted on worker threads that `shutdown` joins
  until a total exit budget of 5 s is used up. Whatever is left is removed by
  the next start's sweep.

### Persistence on disk

```rust
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PersistenceMeta {
    Ephemeral,
    Persistent { #[serde(default)] baseline: Baseline },
    #[serde(other)]
    Unknown,
}

#[serde(rename_all = "snake_case")]
pub enum Baseline { #[default] None, Saved }
```

- In `BrowserMeta.persistence: Option<PersistenceMeta>`, `None` means "written
  by phase 2" and is repaired explicitly to `Persistent { baseline: None }`
  (no `Default` impl that could make new browsers persistent by mistake).
- `Unknown` (a kind written by a later version) and an unreadable `meta.json`
  are never swept, never started, and reported once in a notice.
- Whether a group's browser should run at the next start is not stored on the
  browser. `SavedGroup.browser_open` keeps that meaning and is **derived** at
  save time from the model (`BrowserModel::wants_running`), so it no longer
  flips to `false` while a browser is stopped for a save
  (`src/app.rs:6366-6369`).

### Runtime model

One `BrowserModel` per browser in `src/browsers.rs`; it is the only owner of a
browser's runtime state. `meta.json` is written from it (effect `WriteMeta`),
`browser_open` is derived from it, and the app's `Browser` handles and panes
are keyed by its tokens.

```rust
pub enum BrowserModel {
    Ephemeral  { id: Identity, life: EphemeralLife },
    Persistent { id: Identity, baseline: Baseline, life: PersistentLife },
}

// An ephemeral browser has no Stopped state: stopping one ends it.
pub enum EphemeralLife {
    Starting { token: Token },
    Ready    { token: Token, endpoint: Endpoint },
    Stopping { token: Token, then: EphemeralAfterStop },
    Saving   { then: AfterFirstSave },
}
pub enum EphemeralAfterStop { Dispose, SaveBaseline { then: AfterFirstSave } }
pub enum AfterFirstSave     { Restart, Stop, Delete }

pub enum PersistentLife {
    Stopped,
    Starting { token: Token },
    Ready    { token: Token, endpoint: Endpoint },
    Stopping { token: Token, then: AfterStop },
    Copying  { op: CopyOp, then: AfterCopy },
}
pub enum CopyOp    { SaveBaseline, ResetToBaseline }
pub enum AfterStop { Stay, Restart, Delete, Copy { op: CopyOp, then: AfterCopy } }
pub enum AfterCopy { Restart, Stay, Delete }

impl BrowserModel {
    pub fn step(self, event: Event, tokens: &mut TokenSource)
        -> (Option<BrowserModel>, Vec<Effect>); // None: the browser is gone
    pub fn quit(&self) -> QuitPlan;              // synchronous exit path
    pub fn wants_running(&self) -> bool;
}
```

`Identity` holds the `BrowserMeta` fields plus the session's CDP port (not
serialized). `Token` has a private field; only `TokenSource` in
`src/browsers.rs` creates tokens, so the app can carry a token back in a message
but never fabricate one.

What the types rule out: an endpoint outside `Ready`; a stopped ephemeral
browser; resetting an ephemeral browser; a copy while Chromium runs; a token in
`Stopped`. `ResetToBaseline` with `Baseline::None` is representable in
`Copying { op }` and is prevented by `step` (and checked by the coverage
test).

### Events and effects

```rust
pub enum Event {
    Start,
    Spawned     { token: Token, binary: String },
    SpawnFailed { token: Token, error: String },
    CdpReady    { token: Token, endpoint: Endpoint },
    CdpTimeout  { token: Token },
    Died        { token: Token },
    Stopped     { token: Token },
    CopyDone    { result: Result<(), CopyError> },
    Close, SaveBaseline, ResetToBaseline, Delete,
    OriginRemoved,
}

pub enum Effect {
    Spawn { token: Token, port: Option<u16>, binary: Option<String> },
    Stop { token: Token },          // into_parts + stop worker (phase 1)
    Copy(CopyOp),                   // worker thread
    RemoveProfile,                  // trash rename + worker delete
    RemoveAll,                      // profile + baseline + meta
    WriteMeta,
    PublishEndpoint, UnpublishEndpoint,
    Notice(Notice),
}
```

The app runs effects from a queue: executing a synchronous effect (`Spawn`
returns `Spawned` or `SpawnFailed`) pushes the resulting event onto the queue,
and the loop calls `step` until the queue is empty — no recursion. Browser
messages are handled in one function that ends with the usual `save_state()`;
there is no `SaveState` effect. `browsers::disposition` from phase 2 is
replaced by `step`.

### Transition table

`—` = ignored: no state change, no effect. A token event "matches" when its
token equals the one in the current variant; a non-matching token is always
ignored. E = ephemeral, P = persistent. Effects in brackets.

| Event \ state | P `Stopped` | `Starting(t)` | `Ready(t)` | `Stopping(t, then)` | P `Copying` / E `Saving` |
|---|---|---|---|---|---|
| `Start` | `Starting(new)` [Spawn] | — | — | P: `Stay` → `Restart`, `Copy{then: Stay}` → `then=Restart`, else —; E: — | P: `then=Stay` → `Restart`, else —; E: — |
| `Spawned(t)` | — | record binary; [WriteMeta, Notice if it changed] | — | — | — |
| `SpawnFailed(t)` | — | P: `Stopped` [Notice]; E: gone [RemoveProfile, Notice] | — | — | — |
| `CdpReady(t, ep)` | — | `Ready(t, ep)`, record port [PublishEndpoint] | — | — | — |
| `CdpTimeout(t)` | — | forget port; P: `Stopping(t, Stay)`, E: `Stopping(t, Dispose)` [Stop, Notice] | — | — | — |
| `Died(t)` | — | P: `Stopped` [UnpublishEndpoint]; E: gone [UnpublishEndpoint, RemoveProfile] | same as `Starting` | — (the stop worker reports `Stopped`) | — |
| `Stopped(t)` | — | — | — | per `then` (below) | — |
| `CopyDone(r)` | — | — | — | — | per `then` (below) |
| `Close` | — | P: `Stopping(t, Stay)`, E: `Stopping(t, Dispose)` [Stop, UnpublishEndpoint] | same as `Starting` | P: `Restart` → `Stay`, `Copy{then}` → `then=Stay`, else —; E: `SaveBaseline{then}` → `then=Stop`, else — | P: `Restart` → `Stay`, else —; E: `Restart` → `Stop`, else — |
| `SaveBaseline` | `Copying(Save, Stay)` [Copy] | P: `Stopping(t, Copy{Save, Restart})`; E: `Stopping(t, SaveBaseline{Restart})` [Stop, UnpublishEndpoint] | same as `Starting` | — | — |
| `ResetToBaseline` | `baseline=Saved`: `Copying(Reset, Stay)` [Copy]; else — | P with `Saved`: `Stopping(t, Copy{Reset, Restart})` [Stop, UnpublishEndpoint]; else — | same as `Starting` | — | — |
| `Delete` | gone [RemoveAll] | P: `Stopping(t, Delete)`; E: `Stopping(t, Dispose)` [Stop, UnpublishEndpoint] | same as `Starting` | P: `then=Delete`; E: `Dispose`, `SaveBaseline{then}` → `then=Delete` | `then=Delete` |
| `OriginRemoved` | P: `origin=None` [WriteMeta] | P: `origin=None`, then as `Close` [WriteMeta]; E: as `Delete` | same as `Starting` | P: `origin=None`, then as `Close`; E: as `Delete` | P: `origin=None`, then as `Close`; E: as `Delete` |

`Stopped(t)` in `Stopping(t, then)`:

| `then` | Result |
|---|---|
| P `Stay` | `Stopped` |
| P `Restart` | `Starting(new)` [Spawn] |
| P `Delete` | gone [RemoveAll] |
| P `Copy { op, then }` | `Copying(op, then)` [Copy(op)] |
| E `Dispose` | gone [RemoveProfile] |
| E `SaveBaseline { then }` | `Saving(then)` [Copy(SaveBaseline)] |

`CopyDone(result)`:

| State, `then` | `Ok` | `Err` |
|---|---|---|
| P `Copying(op, Restart)` | Save: `baseline=Saved` [WriteMeta]; → `Starting(new)` [Spawn] | [Notice]; → `Starting(new)` [Spawn] |
| P `Copying(op, Stay)` | Save: `baseline=Saved` [WriteMeta]; → `Stopped` | [Notice]; → `Stopped` |
| P `Copying(op, Delete)` | gone [RemoveAll] | gone [RemoveAll] |
| E `Saving(Restart)` | becomes P `{Saved, Starting(new)}` [WriteMeta, Spawn] | [Notice]; E `Starting(new)` [Spawn] |
| E `Saving(Stop)` | becomes P `{Saved, Stopped}` [WriteMeta] | [Notice]; gone [RemoveProfile] |
| E `Saving(Delete)` | gone [RemoveAll] | gone [RemoveAll] |

`wants_running` is true in `Starting`, `Ready`, `Stopping` with `then` =
`Restart`, `Copy { then: Restart }` or `SaveBaseline { then: Restart }`, and
`Copying`/`Saving` with `then = Restart`; false otherwise.

### Exit path (`quit`)

relm4 does not run `update()` on the way out (`src/app.rs:2473-2475`), so
`Stopped` and `CopyDone` would never arrive. Exit therefore does not go through
`step`. `BrowserModel::quit(&self) -> QuitPlan` (an exhaustive match) says per
browser: keep or trash the profile (ephemeral → trash, persistent → keep), and
whether a copy is being abandoned. `shutdown` then:

1. SIGTERMs every pid in the registry (including those held by stop workers),
   waits the shared grace, SIGKILLs the rest (phase 1).
2. Abandons running copies: the worker threads die with the process. Because a
   baseline or profile is only ever replaced by rename, either the old or the
   new version is intact; leftover `.tmp`/`.old` are handled by the next
   start's sweep.
3. Trashes and deletes ephemeral profiles within the exit budget (see above).

### Save baseline / reset

Both run in `Copying`/`Saving`, i.e. after a clean stop, on a worker thread:

1. Copy `profile` → `baseline.tmp` (reset: `baseline` → `profile.tmp`).
2. Rename the old target to `<target>.old`, rename `.tmp` → target, delete
   `.old`.
3. Report `CopyDone`.
4. Restart if `then = Restart`; Chromium restores its pages
   (`--restore-last-session` is already passed on every launch,
   `src/browser.rs:309`).

On failure (e.g. disk full) the `.tmp` is removed and the previous target is
untouched. On start, the sweep removes `*.tmp` and, where `<target>.old` exists
without `<target>`, renames it back; where both exist, `.old` is deleted.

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
keyring keys. Therefore the binary is pinned per browser: `Spawn` carries the
pinned binary, the app uses it if it is still on `PATH` and otherwise falls
back to `resolve_binary`; `Spawned { binary }` records what was used, with a
notice that logins will be missing when it changed. Browsers from phase 2 pin
on their first start.

### Stable CDP port

Save and reset restart Chromium, and `--remote-debugging-port=0`
(`src/browser.rs:322`) would give it a new port, breaking running agents whose
`KABELSALAT_CDP` was set earlier (`tmux set-environment` only reaches later
processes). So a browser keeps its port for the app session: the first start
uses `0` and `CdpReady` records the port; later `Spawn`s pass it explicitly.
`CdpTimeout` forgets the port, so the next start falls back to `0` and the env
is rewritten as today.

Limits, documented: another local process can take the port while Chromium
restarts, and the browser's WebSocket path changes on every launch
(`src/browser.rs:793-797`). Agents connect through the HTTP endpoint (which
rediscovers the WebSocket path) and re-resolve the endpoint with
`kabelsalat browser` when a connection fails.

### Enforcing exhaustiveness

- **No catch-all arms.** No `_` arm and no bare-binding arm (`other =>`) in any
  match over `BrowserModel`, `EphemeralLife`, `PersistentLife`, the `After*`
  enums, `CopyOp`, `PersistenceMeta`, `Baseline`, `Event` or `Effect` — in
  `src/browsers.rs` and in the effect executor of `src/app.rs`. Or-patterns
  naming the variants are allowed; `..` for struct fields is allowed.
- **One enum per match.** `step` matches on the event, and inside each arm on
  the model and its life — never on a tuple. Clippy's wildcard lint does not
  see `_` inside tuple patterns (checked 2026-12-03: `_` and `other =>` arms
  are rejected, `(_, _)` and `(S::B, _)` pass).
- **Lints.** `src/browsers.rs` starts with
  `#![deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants, clippy::wildcard_in_or_patterns)]`;
  the effect executor in `src/app.rs` carries the same `#[deny(...)]`. CI runs
  `cargo clippy -D warnings`.
- **Tuple matches are rejected by a test**, since clippy cannot: a unit test
  reads `src/browsers.rs` and the executor section of `src/app.rs` (between
  marker comments; the marker strings are defined outside the checked region)
  and fails if it finds the needle, built at runtime as `concat!("match", " (")`
  so the test does not match itself.
- **No `matches!` / `if let` for decisions** on these enums; read-only accessors
  are full matches too.
- **Coverage test.** `fn state_index(&BrowserModel) -> usize` and
  `fn event_index(&Event) -> usize` are exhaustive matches without wildcard
  (state index over model kind × life variant × `then`). A test builds one
  sample per index, asserts the samples cover every index, and runs `step` on
  **every** (state, event) pair, with matching and with stale tokens. A new
  variant fails to compile until it has an index and fails the test until it
  has a sample. Invariants checked for every pair:
  - the result equals the transition table (the table is encoded as the test's
    expectation);
  - `Spawn` only on a transition into `Starting`, with a new token;
  - `Copy` only into `Copying`/`Saving`; never `ResetToBaseline` with
    `Baseline::None`;
  - `RemoveProfile` never for a persistent browser; `RemoveAll` only after
    `Delete` (or `OriginRemoved` of an ephemeral browser);
  - a stale token never changes the state or emits an effect.

### Tests

- The coverage test above, plus named tests for every row of the three tables.
- `quit`: every variant → plan.
- `wants_running` for every variant.
- Repair: `persistence: None` → `Persistent { None }`; `Unknown` and an
  unreadable meta → never swept, never started.
- `copy_profile` on a fixture with dangling `Singleton*` symlinks, a cache
  directory, nested files and modes.
- Baseline swap: success; failure leaves the old target; `.old` recovery with
  and without the target.
- Binary pinning: pinned present → used; absent → fallback and notice; none
  pinned → resolved and recorded (pure over a fabricated `PATH` lookup).
- Source check: no tuple match in the checked regions.
- `meta.json` round trip of every `PersistenceMeta` variant, a missing
  `baseline`, an unknown `kind`.

## Documentation (with phase 3)

- `skills/kabelsalat/SKILL.md`, browser section: the browser is ephemeral unless
  the user saved a baseline; an agent cannot save one and asks the user to log
  in and choose "Save baseline" when a workflow needs a lasting login; the
  endpoint is kept across save/reset within a session but can change, so
  re-resolve with `kabelsalat browser` on connection errors; a persistent,
  logged-in profile is reachable by any local process through the
  unauthenticated CDP endpoint.
- `README.md`: the three actions; "Close browser" deletes the profile only of
  an ephemeral browser.
- `CLAUDE.md`: `src/browsers.rs` in the lists of pure, unit-tested modules;
  runtime fact for `browser-profiles/` and `meta.json`; the rule that nothing
  automatic deletes a persistent profile.
- `2026-07-24-browser-pane-design.md`: note pointing here for the changed
  death rule and profile location.

## Out of scope here

Everything listed under sub-projects 4 and 5 in the overview: sharing browsers
between groups, the global pane host, the `+` menu, naming beyond the group
name, `kabelsalat browser <name>` / `list`, env fan-out across groups.
