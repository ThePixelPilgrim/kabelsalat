# Persistent browser profiles (sub-projects 1–3)

Sub-projects 1–3 of `2026-12-02-shared-browsers-design.md`: a clean stop, a
browser identity with its own disk layout, and ephemeral vs persistent profiles
with save baseline / reset / delete. Each phase lands on its own and leaves
`main` working. The one-browser-per-group model, the per-group pane host and the
CLI stay as they are; sharing browsers between groups is sub-project 4.

File and line references are to `shared-browsers` at `65fa776` (verified
2026-12-04; `src/` is unchanged since `main` at `00c33ea`).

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
- **Where the code goes** (CLAUDE.md): decisions in the new pure module
  `src/browsers.rs` (no GTK, no signals, no threads; file I/O only below a
  directory a test passes in, like `src/state.rs`); processes, signals and
  worker threads in `src/browser.rs`; `src/app.rs` only wires.

## Phase 1 — Clean stop

No visible change except that closing a browser no longer freezes the window.

### Problem

- Teardown sends SIGTERM to Chromium's process group, waits `TERM_GRACE`
  (300 ms, `src/browser.rs:64-69`), then SIGKILL. That is too short for Chromium
  to flush cookies, so a fresh login can be lost on app exit.
- The wait sleep-polls on the caller's thread, and every caller is the GTK
  thread: `terminate_child` (`src/browser.rs:654-696`) from a close
  (`src/app.rs:3773`) and from `Drop` (`src/browser.rs:639-646` → `teardown`,
  `:436-449`); `terminate_children` (`src/browser.rs:567-637`) via
  `shutdown_all` (`:471-497`) from app exit (`src/app.rs:2451-2455`) and from
  `prune_empty_groups` (`src/app.rs:5127-5134`). Raising the grace there would
  freeze the UI.
- Chromium runs in its own process group without a parent-death signal
  (`src/browser.rs:505-515`). After an app crash it survives and holds
  `SingletonLock`, so a later start on that profile hands off to the orphan
  instead of opening in our pane.
- `CdpReady(usize, …)` and `BrowserDied(usize)` (`src/app.rs:914`, `:903`) are
  keyed by the group id only. A late message from a closed browser is applied
  to the next browser of the same group (the `CdpReady` handler,
  `src/app.rs:1963-1985`, installs on whatever `group.browser` is).

### Design

- **Grace.** `browser::BROWSER_STOP_GRACE = 3 s` replaces `TERM_GRACE`
  (`android.rs` keeps its own `STOP_GRACE`, `src/android.rs:244`, and keeps
  calling `browser::terminate_child`). Sequence as today: SIGTERM to the
  process group, wait until the leader has exited or the grace has elapsed,
  SIGKILL the group. No CDP `Browser.close`: there is no WebSocket client in
  the dependency tree, and SIGTERM is Chromium's clean shutdown path.
- **Incarnation token.** `browsers::Token` (private `u64` field; `Debug, Clone,
  Copy, PartialEq, Eq, Hash`) is created only by `browsers::TokenSource::next`,
  so the app can carry a token back in a message but never fabricate one. One
  `TokenSource` per app; every spawn gets a fresh token, stored on the
  `Browser`. `Msg` is `Clone + Send` (worker threads send it), which `Token`
  satisfies.
- **Taking a browser apart.** `Browser` has a `Drop` impl, so fields cannot be
  moved out of it. It gets `fn into_parts(self) -> BrowserParts` (implemented
  with `ManuallyDrop`), `BrowserParts { pane: WaylandPane, child: Child,
  profile: PathBuf, token: Token }`. This is the only way to stop a browser.
- **The pane outlives the process.** `WaylandPane::close()` shuts the Wayland
  socket; closing it before Chromium has exited would turn the clean stop into
  a crash. So the pane stays alive, unparented, until the process is gone
  (klamottenkiste v0.2.1 documents this: unmapping only pauses the pump, the
  compositor runs on its own thread). `close()` joins that thread and is only
  called on the GTK thread, after the client has gone.
- **Pid registry.** `browser::LivePids` (`Clone`, an `Arc<Mutex<HashSet<u32>>>`;
  a poisoned lock is recovered with `into_inner`, never a panic). `spawn`
  inserts the child's pid (= its process group); the entry is removed only
  after the child has been reaped, so a pid in the registry cannot have been
  reused.
- **User close and prune (off the GTK thread).** `into_parts`; remove the page
  from the host; rename the profile aside (`move_profile_aside`,
  `src/browser.rs:738-753`, as today — the path is free at once, so reopening
  immediately gets a fresh profile while the old Chromium winds down in the
  renamed directory); keep the pane in `App.stopping_panes: HashMap<Token,
  WaylandPane>`; `browser::stop_in_background(child, trash, pids, done)`. The
  worker thread (`kabelsalat-browser-stop`) runs `terminate_child(child,
  BROWSER_STOP_GRACE)`, removes the pid from the registry, deletes the trash
  directory, and calls `done`, which sends `Msg::BrowserStopped(token)`. On
  arrival the pane is taken out of `stopping_panes` and `close()`d. If the
  thread cannot be spawned: SIGKILL the group, reap, delete, `done` — never a
  blocking wait.
- **Death.** `BrowserDied` means the leader has already exited:
  `into_parts`, `browser::reap_dead(child, pids)` (`terminate_child` with a
  zero grace: reaps and SIGKILLs group remnants, does not block), `close()` the
  pane. The profile is kept, as today.
- **Stale messages.** `CdpReady(usize, Token, Option<CdpEndpoint>)` and
  `BrowserDied(usize, Token)`; a message whose token is not that of the group's
  current browser is dropped (`browsers::token_current(current: Option<Token>,
  got: Token) -> bool`).
- **`Drop` never blocks.** A `Browser` dropped without `into_parts` (a bug or a
  panic path) runs `browser::kill_now(&mut child, &pids)`: SIGKILL the group,
  `try_wait`, remove the pid. It deletes nothing and logs to stderr.
- **App exit** is the one place that blocks (the window is closing anyway).
  `shutdown` (`src/app.rs:2421-2476`) calls `save_state()` **before** stopping
  browsers (today it runs last and relies on the dead handles still sitting on
  their groups), then takes every browser apart and calls
  `browser::stop_all_at_exit(children, pids, BROWSER_STOP_GRACE)`: SIGTERM and
  wait for its own children with one shared deadline (`terminate_children`),
  then wait until the registry is empty or the same deadline has passed — that
  covers children a stop worker still holds — and SIGKILL the groups left in
  it. Then all panes (taken apart now, and those in `stopping_panes`) are
  closed.
- **Orphans.** Pure `browsers::lock_owner(link_target: &str, hostname: &str,
  proc_root: &Path, profile_paths: &[&Path]) -> Option<u32>`:
  `<profile>/SingletonLock` is a symlink to `<hostname>-<pid>`; the owner counts
  if the hostname is ours and `<proc_root>/<pid>/cmdline` (NUL-separated) has an
  argument equal to `--user-data-dir=<p>` for one of `profile_paths` (phase 2
  passes the current and the pre-migration path). `browser::reap_orphans(
  profiles, grace)` reads the links, SIGTERMs every owner's process group,
  waits one shared grace for `/proc/<pid>` to disappear, SIGKILLs the rest.
- **Orphans are reaped once, at start-up, off the GTK thread.** Orphans only
  come from a previous app instance. The maintenance thread
  (`start_browser_maintenance`, `src/app.rs:4050-4088`) runs `reap_orphans` over
  every directory in `browsers/`, then the existing sweep, then sends
  `Msg::BrowserMaintenanceDone`. Browser starts wait for it: the start-up
  restores are queued on arrival instead of directly, and an `Alt-2` or
  `kabelsalat browser` that would spawn earlier adds the group to
  `pending_browser_restore` instead (`browsers::spawn_gate(maintenance_done:
  bool) -> SpawnGate { Now, Queue }`). This also removes today's race between
  the sweep thread and the restore spawns. Normally the wait is milliseconds;
  after a crash with a surviving Chromium, up to the grace.

### Changes

| Where | Change |
|---|---|
| `src/lib.rs:7-20` | `pub mod browsers;` |
| `src/browsers.rs` (new) | `Token`, `TokenSource`, `token_current`, `lock_owner`, `spawn_gate` |
| `src/browser.rs` | `BROWSER_STOP_GRACE` replaces `TERM_GRACE` (`:69`); `LivePids`; `Browser::spawn` gains `token: Token, pids: &LivePids`; `Browser::token()`; `BrowserParts`, `into_parts`; `stop_in_background`, `reap_dead`, `kill_now`, `stop_all_at_exit`, `reap_orphans`; `Drop` (`:639-646`) calls `kill_now`. Removed: `teardown` (`:436-449`), `detach` (`:455`), `shutdown_all` (`:471-497`), `ProfileDisposition` (`:79-88`), the fields `torn_down`, `disposition`, `profile_handled` (`:233-249`). `terminate_child`, `terminate_children`, `remove_profile_in_background` stay |
| `src/app.rs` `Msg` | `CdpReady` (`:914`) and `BrowserDied` (`:903`) gain the token; new `BrowserStopped(Token)`, `BrowserMaintenanceDone` |
| `src/app.rs` `App` | new fields `tokens: TokenSource`, `live_pids: LivePids`, `stopping_panes`, `browser_maintenance_done: bool` |
| `close_browser` (`:3752-3776`) | loses the disposition; body as "User close" above. New `browser_died(id, token)` for `:1945-1947` |
| `prune_empty_groups` (`:5127-5134`) | each dying browser goes the "User close" way; `:5114-5121` unchanged |
| `shutdown` (`:2421-2476`) | `save_state()` moved before the browser stop; `stop_all_at_exit` |
| spawn sites (`:3725`, `open_browser` `:4319-4362`, `restore_browser` `:4103-4137`) | pass token and registry; honour `spawn_gate` |
| `start_cdp_poll` (`:3971-4002`), `poll_browsers` (`:4006`) | send the browser's token |
| `start_browser_maintenance` (`:4050-4088`) | reap, sweep, report; restores queued on `BrowserMaintenanceDone` |

Order of work: (1) `browsers.rs` with token, `token_current`, `lock_owner`,
`spawn_gate`; (2) `LivePids`, `kill_now`, `reap_dead`, `stop_in_background`,
`stop_all_at_exit`, `reap_orphans` next to the existing process tests; (3)
`into_parts`, `Drop`, removal of `teardown`/`ProfileDisposition`, and the
`app.rs` wiring in one step (they do not compile apart).

### Tests

`src/browsers.rs`:

- `tokens_never_repeat`; `token_current`: equal → true, different → false, no
  current browser → false.
- `lock_owner`: other host; dead pid; live pid with a different profile; live
  pid with the current path; live pid with the pre-migration path; path that is
  only a prefix of the argument; malformed link (no `-`, non-numeric pid).
- `spawn_gate`: done → `Now`, not done → `Queue`.

`src/browser.rs` (real child processes, like the existing `terminate_*` tests):

- `stop_in_background` reaps a well-behaved child and calls `done`; escalates
  when SIGTERM is ignored; removes the pid from the registry; deletes the trash
  directory only after the child has exited; with `trash = None` deletes
  nothing.
- `kill_now` returns without waiting on a child that ignores SIGTERM and leaves
  the registry empty; `reap_dead` on an exited child takes its grandchildren.
- `stop_all_at_exit`: own children share one deadline; a child held by a
  running stop worker that ignores SIGTERM is gone afterwards; an empty
  registry returns at once.
- `reap_orphans` ends a `sh` child whose argv carries
  `--user-data-dir=<profile>` and whose pid a fabricated `SingletonLock` names;
  leaves a process alone whose argv names another profile.

## Phase 2 — Browser identity and disk layout

No visible change. Close still deletes the profile, death and app exit keep it.

### Problem

- Profiles live at `<state_dir>/browsers/<group-uuid>` (`src/browser.rs:780-782`)
  and the start-up sweep deletes any entry whose name is not a live group uuid
  (`src/browser.rs:887-937`). A corrupt `state.json` (which loads as defaults,
  `src/state.rs:372-395`) or a downgrade therefore deletes profiles.
- `prune_empty_groups` removes `profile_dir(group.uuid)` and the group's browser
  (`src/app.rs:5114-5134`).

### Design

#### Disk layout and `meta.json`

```
<state_dir>/browser-profiles/<browser-uuid>/meta.json   identity, written first
<state_dir>/browser-profiles/<browser-uuid>/profile/    Chromium --user-data-dir
<state_dir>/browser-profiles/<browser-uuid>/baseline/   phase 3
```

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserMeta {
    pub uuid: String,
    pub name: String,                  // group name at creation
    pub origin_group: Option<String>,  // group uuid; None = "no group"
    pub migrated_from: Option<String>, // old directory name (a group uuid)
    // phase 3 adds: binary, persistence
}
```

- `meta.json` is written atomically (temp file, `sync_all`, rename, like
  `state::save`, `src/state.rs:342-351`) **before** `profile/` is created. A
  browser directory without a readable `meta.json` is never started and never
  deleted; an empty one is removed (`rmdir`).
- Browser directories and `profile/` are created with mode 0700 (today 0755).
- A new root: an older binary never looks into `browser-profiles/`. Unknown
  fields are ignored on read, so a phase-2 binary reads a phase-3 meta; it
  never rewrites a meta it did not create.
- `SavedGroup` (`src/state.rs:21-69`) gains `#[serde(default)] browser:
  Option<String>` (browser uuid). `state.json` holds no browser list.
  `Group` (`src/app.rs:411`) gains `browser_uuid: Option<String>`.
- `Browser::spawn(profile: &Path, default_url, token, pids)` takes the profile
  path instead of deriving it from the group uuid; `start_cdp_poll` uses
  `Browser::profile()` instead of rebuilding the path
  (`src/app.rs:3978-3979`). Seeding and `default_url` still apply only when
  `profile/` did not exist.

#### Lifetime of a browser directory in phase 2

| Event | Today | Phase 2 |
|---|---|---|
| Start, group has no link | profile created on spawn | new uuid, `write_meta`, link, spawn; a failed spawn removes the directory and the link |
| Start, group linked | — | spawn on the linked profile |
| Close | profile trashed | directory trashed, link cleared |
| Death, app exit | profile kept | directory and link kept |
| Prune | profile trashed | linked directory trashed (running or not) |

`reclaimable_profiles` is replaced by the last row.

#### Functions in `src/browsers.rs`

- Paths: `root(state_dir)`, `browser_dir(state_dir, uuid)`, `meta_path(dir)`,
  `profile_path(dir)`; `OLD_ROOT = "browsers"`, `ROOT = "browser-profiles"`.
- `write_meta(dir, &BrowserMeta) -> io::Result<()>` (creates `dir` 0700),
  `read_meta(dir) -> MetaRead { Ok(BrowserMeta), Missing, Unreadable(String) }`.
- `scan(state_dir) -> Scan { browsers: Vec<ScanEntry>, old: Vec<String> }`,
  `ScanEntry { name: String, meta: MetaRead, children: Vec<String> }`; a
  missing root is an empty scan.
- `plan_migration`, `plan_sweep`, `plan_links` below.

#### Migration (meta first, idempotent, nothing deleted)

`plan_migration(groups: &[GroupRef], scan: &Scan, new_uuid: &mut dyn FnMut()
-> String) -> Vec<MigrationStep>`, `GroupRef { uuid, name, browser:
Option<String> }`. **Every** directory under `browsers/` except `.trash-*` is
migrated, with or without a group; directories without a group become browsers
with `origin_group = None` instead of being swept.

```rust
pub enum MigrationStep {
    CreateMeta(BrowserMeta),                     // directory + meta.json
    Link { group_uuid: String, browser_uuid: String },
    Rename { old: String, browser_uuid: String },// browsers/<old> -> <uuid>/profile
}
```

Per old directory `d`:

1. Target = the scanned browser with `migrated_from = d` and **no** `profile/`
   (a replay); otherwise `CreateMeta` with a new uuid, `name` = the group's
   name or `d`, `origin_group` = the group whose uuid is `d`, if it exists.
2. `Link` if that group exists and has no `browser` yet. A group that already
   links another browser keeps it; `d` is migrated without a link.
3. `Rename`.

Execution, on the GTK thread at start-up (a few small files and renames), in
`restore_or_fresh` (`src/app.rs:2540`) right after the state is loaded and
before `prune_empty_groups` (`:2735`): all `CreateMeta`, then all `Link`s and
**one** `state.json` write, then the `Rename`s. If the write fails, the links
are undone in memory and no rename happens; the next start re-plans. A failed
rename (e.g. `EXDEV`, the old root is a symlink to another filesystem) leaves
the old directory, shows one notice, and is retried by the next start through
rule 1.

| Crash / failure | Next start |
|---|---|
| after some `CreateMeta` | rule 1 reuses the metas |
| after the state write | groups link metas without `profile/`; rule 1 finds them, `Rename` completes |
| state write failed | same as the first row; a group that started a new browser meanwhile keeps it (rule 2) |
| rename failed | retried |

A group linked to a browser without `profile/` whose old directory is gone
simply starts with a fresh profile.

**Downgrade.** An older binary never sees `browser-profiles/`; it starts fresh
per-group profiles under `browsers/` and drops `group.browser` from
`state.json`. Re-upgrading migrates those directories as further browsers
(rule 1: the earlier meta already has a `profile/`) and links each group to the
new one (rule 2: the link was dropped). The earlier browsers stay on disk with
their origin group in `meta.json`. Nothing is lost, the user may see duplicates
(sub-project 4 lists them).

#### Links

`plan_links(groups, scan) -> Vec<String>` returns the uuids of groups whose
`browser` names a directory that is missing or has no readable meta; the app
clears those links (in memory, persisted by the next `save_state`). Runs after
the migration. Nothing is deleted.

#### Sweep

`plan_sweep(scan: &Scan) -> Vec<SweepStep>` over the scan taken at start-up,
executed on the maintenance thread before `BrowserMaintenanceDone`, i.e. before
any spawn:

```rust
pub enum SweepStep {
    RemoveTree(PathBuf),             // relative to state_dir
    RemoveEmptyDir(PathBuf),
    // phase 3 adds: Rename { from, to }
}
```

- `RemoveTree` for every `.trash-*` entry in both roots (a trash entry may
  contain `baseline/`; the trash rule wins);
- `RemoveEmptyDir` for a browser directory without children, and for the old
  root (it fails harmlessly while not empty);
- in phase 2 **no** other browser directory is removed. A crash between a
  close and its trash rename is impossible (the rename is the close); a crash
  before the trash is deleted is cleaned by the first rule.

The sweep does not depend on `state.json`, so a corrupt or missing state file
cannot cause deletions. `reap_orphans` (phase 1) now runs over every
`<browser>/profile`, passing `browsers/<migrated_from>` as the second path.

### Changes

| Where | Change |
|---|---|
| `src/browsers.rs` | `BrowserMeta`, paths, `write_meta`, `read_meta`, `scan`, `plan_migration`, `plan_links`, `plan_sweep` |
| `src/state.rs:21-69` | `SavedGroup.browser` |
| `src/browser.rs` | `spawn` takes the profile path and creates it 0700 (`:297`). Removed: `profile_dir` (`:780-782`), `profiles_root`, `PROFILES_SUBDIR` (`:31`), `is_stale_profile` and `sweep_profiles` (`:887-937`), and their tests. New `run_sweep(state_dir, &[SweepStep])` |
| `src/app.rs` | `Group.browser_uuid`; removed `reclaimable_profiles` (`:6399`), `profile_sweep_allowed` (`:6425`), `uuids_unpersisted`'s sweep gate (`:4057`) and their tests (`:8164-8207`, `:8663-8676`); migration in `restore_or_fresh`; spawn sites, `close_browser`, `prune_empty_groups` (`:5114-5134`) per the lifetime table; `save_state` (`:2764-2849`) writes the link |

Order of work: meta and paths → `scan` → `plan_sweep` → `plan_migration` →
`plan_links` → `SavedGroup.browser` → `browser.rs` → `app.rs`.

### Tests

`src/browsers.rs` (over `tempfile` directories and fabricated scans):

- `meta.json` round trip; unknown extra field accepted; `read_meta`: missing,
  truncated JSON; `write_meta` creates the directory 0700 and leaves no temp
  file.
- `scan`: no roots; both roots; entries with and without meta.
- `plan_migration`: fresh install (no steps); old directory with its group;
  old directory without a group (`origin_group = None`, name = directory
  name, no link); `.trash-*` in the old root ignored; replay after
  `CreateMeta` (meta reused, no second meta); replay after the state write
  (only `Rename`); already migrated (old root empty → no steps); group already
  linked elsewhere (migrated, no `Link`); downgrade/re-upgrade (meta with the
  same `migrated_from` and a `profile/` → new meta, `Link`).
- `plan_links`: link to a missing directory; to a directory with unreadable
  meta; a healthy link is kept.
- `plan_sweep`: trash containing `baseline/` removed; trash in the old root
  removed; empty browser directory removed; directory without meta but with
  children kept; directory with meta kept.

`src/state.rs`: round trip with `browser`; an old `state.json` without it
loads as `None`.

## Phase 3 — Persistence

### User-visible behaviour

A context menu on the browser tab (right click) and the existing header menu
(`src/app.rs:1300-1333`) offer the same entries:

- **Save baseline** — no confirmation the first time; once a baseline exists
  the label is "Update baseline…" and it asks for confirmation, because the old
  baseline is replaced and cannot be restored (no previous baseline is kept).
- **Reset to baseline…** — only with a baseline, with confirmation.
- **Delete completely…** — with confirmation.
- A lock icon on the browser tab of a persistent browser.

All three work on a running and on a stopped persistent browser. On a running
one they stop it, act, and (save, reset) start it again; on a stopped one it
stays stopped. While a browser is stopped or being copied its tab is gone (the
pane area hides if it holds nothing else, and comes back with the restart), so
the header menu button is shown whenever the active group is linked to a
browser, not only while one runs.

| Situation | Ephemeral | Persistent |
|---|---|---|
| Close browser | stopped, profile deleted | stopped, profile kept; `Alt-2` restarts it |
| Chromium dies | profile deleted | profile kept, stopped |
| No CDP endpoint after 10 s | stopped, profile deleted, notice | stopped, kept, notice |
| App exit | profile deleted during shutdown (bounded, see below) | kept |
| App start | gone; a group whose browser ran gets a fresh one | restarted if its group's browser ran, with its continuing profile |
| Group removed (prune) | stopped, deleted | stopped, kept, `origin_group = None` |
| Save baseline | becomes persistent once the copy succeeded | baseline replaced |
| Reset to baseline | — | profile replaced by a copy of the baseline |
| Delete completely | as close | stopped, profile + baseline + meta deleted |

- A persistent browser always restarts from its continuing profile (history,
  open pages, cookies refreshed since the baseline). Only Reset goes back.
- Browsers from phase 2 (no `persistence` in their meta, including all
  migrated ones) are **persistent without a baseline**: their profiles already
  survive restarts today. Reset is disabled until the user saves one.
- A group whose browser was closed (ephemeral) or deleted gets a new ephemeral
  one on the next `Alt-2` — immediately, also while the old Chromium is still
  winding down.
- A persistent browser whose group was pruned has no group to show it until
  sub-project 4 adds the `+` menu; it stays on disk. Accepted for the interim:
  phases 1–3 offer no UI to start or delete it.
- An ephemeral browser that dies loses its profile. This reverses today's rule
  that an unexpected exit keeps the profile (`src/app.rs:1945-1947`).
- A browser that does not publish a CDP endpoint is stopped. Today it keeps
  running without one (`src/app.rs:1976-1978`); see "Open decisions".
- **App exit is bounded** by `EXIT_BUDGET = 5 s` in total, the stop grace
  included: after the processes have exited, every directory to remove is
  renamed to `.trash-*` (cheap, the browser is gone from its path), then
  deleted on worker threads; `shutdown` waits for them on a channel
  (`recv_timeout`; `JoinHandle` has no timed join) until the budget is used
  up. Whatever is left is removed by the next start's sweep.

### Persistence on disk

```rust
pub struct BrowserMeta {
    // … phase 2 fields …
    #[serde(default)] pub binary: Option<String>,           // a BROWSER_CANDIDATES name
    #[serde(default)] pub persistence: Option<PersistenceMeta>, // None = written by phase 2
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PersistenceMeta {
    Ephemeral,
    Persistent { #[serde(default)] baseline: Baseline },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Baseline { #[default] None, Saved }
```

Checked 2026-12-04 against serde 1.0.229: `{"kind":"ephemeral"}`,
`{"kind":"persistent","baseline":"none"|"saved"}`; a missing `baseline` is
`None`; an unknown `kind` (with or without extra fields) is `Unknown`; a
missing or `null` `persistence` is `None`; `{}` and an unknown `baseline`
value are errors, i.e. the meta is `Unreadable`.

`BrowserModel::load(meta: BrowserMeta, has_baseline: bool) -> Load`
(`has_baseline`: the scan saw a `baseline/` directory):

| `persistence` | `Load` | Then |
|---|---|---|
| `None` | `Model(Persistent { baseline: None, life: Stopped }), rewrite = true` | the app writes the meta once (`Persistent`), so later versions need not know the phase-2 form |
| `Persistent { baseline }` | `Model(…Stopped), rewrite = false` | |
| `Ephemeral`, `has_baseline` | `Model(Persistent { baseline: Saved, life: Stopped }), rewrite = true` | a crash hit between the first save's rename of `baseline.tmp` (its commit point) and `WriteMeta` |
| `Ephemeral` otherwise | `Skip` | removed by the sweep |
| `Unknown` | `Skip` | kept, see below |

In phase 3 `plan_links` clears every link to a browser that yields no model.

- No `Default` for `PersistenceMeta`: a new browser is ephemeral because
  `BrowserModel::create` says so, not by default.
- `Unknown` (a kind written by a later version) and an unreadable `meta.json`
  are never swept, never started, never rewritten, and reported together in
  one notice at start-up. Their group is unlinked like any other without a
  model, so `Alt-2` gives it a new ephemeral browser; the directory stays on
  disk.
- Whether a group's browser should run at the next start is not stored on the
  browser. `SavedGroup.browser_open` keeps that meaning and is **derived** at
  save time: `browser_open_desired` (`src/app.rs:6366-6368`) takes
  `BrowserModel::wants_running()` of the linked browser instead of
  `has_browser`, so it stays `true` while a browser is stopped for a save.

### Runtime model

One `BrowserModel` per browser in `src/browsers.rs`; it is the only owner of a
browser's runtime state. `meta.json` is written from it (effect `WriteMeta`),
`browser_open` is derived from it, and the app's `Browser` handles and panes
are keyed by its tokens.

```rust
pub struct Identity {
    pub uuid: String,
    pub name: String,
    pub origin_group: Option<String>,
    pub migrated_from: Option<String>,
    pub binary: Option<String>,
    pub port: Option<u16>,           // this session's CDP port, not serialized
}

pub enum BrowserModel {
    Ephemeral  { id: Identity, life: EphemeralLife },
    Persistent { id: Identity, baseline: Baseline, life: PersistentLife },
}

// An ephemeral browser has no Stopped state: stopping one ends it.
pub enum EphemeralLife {
    Starting { token: Token },
    Ready    { token: Token, endpoint: CdpEndpoint },
    Stopping { token: Token, then: EphemeralAfterStop },
    Saving   { then: AfterFirstSave },
}
pub enum EphemeralAfterStop { Dispose, SaveBaseline { then: AfterFirstSave } }
pub enum AfterFirstSave     { Restart, Stop, Delete }

pub enum PersistentLife {
    Stopped,
    Starting { token: Token },
    Ready    { token: Token, endpoint: CdpEndpoint },
    Stopping { token: Token, then: AfterStop },
    Copying  { op: CopyOp, then: AfterCopy },
}
pub enum CopyOp    { SaveBaseline, ResetToBaseline }
pub enum AfterStop { Stay, Restart, Delete, Copy { op: CopyOp, then: AfterCopy } }
pub enum AfterCopy { Restart, Stay, Delete }

impl BrowserModel {
    /// A new ephemeral browser: `Ephemeral/Starting(new)`, [WriteMeta, Spawn].
    pub fn create(id: Identity, tokens: &mut TokenSource) -> (BrowserModel, Vec<Effect>);
    pub fn load(meta: BrowserMeta) -> Load;
    pub fn step(self, event: Event, tokens: &mut TokenSource)
        -> (Option<BrowserModel>, Vec<Effect>); // None: the browser is gone
    pub fn id(&self) -> &Identity;
    pub fn meta(&self) -> BrowserMeta;            // persistence from the variant
    pub fn endpoint(&self) -> Option<&CdpEndpoint>;
    pub fn wants_running(&self) -> bool;
    pub fn doomed(&self) -> bool;
    pub fn quit(&self) -> QuitAction;             // Keep | Remove
    pub fn menu(&self) -> Menu;
}
```

All of these derive `Debug, Clone, PartialEq, Eq`. `CdpEndpoint` is the
existing `browser::CdpEndpoint` (`src/browser.rs:793-797`). `Identity` holds no
persistence, so it cannot disagree with the variant.

What the types rule out: an endpoint outside `Ready`; a stopped ephemeral
browser; resetting an ephemeral browser; a copy while Chromium runs; a token in
`Stopped`. Representable but never produced by `step`, and asserted by the
coverage test: `ResetToBaseline` with `Baseline::None`. `Copy { then: Delete }`
and `SaveBaseline { then: Delete }` inside `Stopping` are not produced either
(`Delete` replaces the whole `then`), but `step` handles them like any other.

### Events and effects

```rust
pub enum Event {
    Start,
    Spawned     { token: Token, binary: String },
    SpawnFailed { token: Token, error: String },
    CdpReady    { token: Token, endpoint: CdpEndpoint },
    CdpTimeout  { token: Token },
    Died        { token: Token },
    Stopped     { token: Token },
    CopyDone    { result: Result<(), CopyError> },   // CopyError(String)
    Close, SaveBaseline, ResetToBaseline, Delete,
    OriginRemoved,
}

pub enum Effect {
    Spawn { token: Token, port: Option<u16>, binary: Option<String> },
    Stop { token: Token },
    Copy(CopyOp),
    RemoveDir,                      // the whole browser directory
    WriteMeta,
    PublishEndpoint, UnpublishEndpoint,
    Notice(Notice),
}

pub enum Notice {
    SpawnFailed(String),
    CdpTimeout,
    CopyFailed { op: CopyOp, error: String },
    BinaryChanged { from: String, to: String },
}
```

There is one removal effect: an ephemeral browser has no baseline, so removing
"the profile" and removing "everything" are the same directory.

### Transition table

`—` = ignored: no state change, no effect. A token event applies only when its
token equals the one in the current variant; otherwise it is ignored. E =
ephemeral, P = persistent. Effects in brackets, in emission order. A cell
without E/P applies to both.

| Event \ state | P `Stopped` | `Starting(t)` | `Ready(t)` | `Stopping(t, then)` | P `Copying(op, then)` / E `Saving(then)` |
|---|---|---|---|---|---|
| `Start` | `Starting(new)` [Spawn] | — | — | P: `Stay` → `Restart`; `Copy{op, Stay}` → `Copy{op, Restart}`; else —. E: `SaveBaseline{Stop}` → `SaveBaseline{Restart}`; else — | `Stay`/`Stop` → `Restart`; else — |
| `Spawned(t, b)` | — | `binary = b`; [WriteMeta] if it differs, plus [Notice(BinaryChanged)] if one was pinned | — | — | — |
| `SpawnFailed(t)` | — | P: `Stopped` [Notice]; E: gone [RemoveDir, Notice] | — | — | — |
| `CdpReady(t, ep)` | — | `Ready(t, ep)`, `port = ep.port` [PublishEndpoint] | — | — | — |
| `CdpTimeout(t)` | — | `port = None`; P: `Stopping(t, Stay)`, E: `Stopping(t, Dispose)` [Stop, Notice] | — | — | — |
| `Died(t)` | — | P: `Stopped` [UnpublishEndpoint]; E: gone [UnpublishEndpoint, RemoveDir] | as `Starting` | — (the stop worker reports `Stopped`) | — |
| `Stopped(t)` | — | — | — | per `then`, below | — |
| `CopyDone(r)` | — | — | — | — | per `then`, below |
| `Close` | — | P: `Stopping(t, Stay)`, E: `Stopping(t, Dispose)` [UnpublishEndpoint, Stop] | as `Starting` | P: `Restart` → `Stay`; `Copy{op, Restart}` → `Copy{op, Stay}`; else —. E: `SaveBaseline{Restart}` → `SaveBaseline{Stop}`; else — | P: `Restart` → `Stay`; E: `Restart` → `Stop`; else — |
| `SaveBaseline` | `Copying(Save, Stay)` [Copy(Save)] | P: `Stopping(t, Copy{Save, Restart})`; E: `Stopping(t, SaveBaseline{Restart})` [UnpublishEndpoint, Stop] | as `Starting` | — | — |
| `ResetToBaseline` | `Saved`: `Copying(Reset, Stay)` [Copy(Reset)]; else — | P with `Saved`: `Stopping(t, Copy{Reset, Restart})` [UnpublishEndpoint, Stop]; else — | as `Starting` | — | — |
| `Delete` | gone [RemoveDir] | P: `Stopping(t, Delete)`; E: `Stopping(t, Dispose)` [UnpublishEndpoint, Stop] | as `Starting` | P: `Stopping(t, Delete)`; E: `Stopping(t, Dispose)` | `then = Delete` |
| `OriginRemoved` | `origin_group = None` [WriteMeta] | P: `origin_group = None` [WriteMeta], then as `Close`; E: as `Delete` | as `Starting` | as `Starting` | as `Starting` |

`UnpublishEndpoint` is idempotent, so it is also emitted from `Starting`.

`Stopped(t)` in `Stopping(t, then)`:

| `then` | Result |
|---|---|
| P `Stay` | `Stopped` |
| P `Restart` | `Starting(new)` [Spawn] |
| P `Delete` | gone [RemoveDir] |
| P `Copy { op, then }` | `Copying(op, then)` [Copy(op)] |
| E `Dispose` | gone [RemoveDir] |
| E `SaveBaseline { then }` | `Saving(then)` [Copy(SaveBaseline)] |

`CopyDone(result)`:

| State | `Ok` | `Err` |
|---|---|---|
| P `Copying(op, Restart)` | Save: `baseline = Saved` [WriteMeta]; → `Starting(new)` [Spawn] | → `Starting(new)` [Notice, Spawn] |
| P `Copying(op, Stay)` | Save: `baseline = Saved` [WriteMeta]; → `Stopped` | → `Stopped` [Notice] |
| P `Copying(op, Delete)` | gone [RemoveDir] | gone [RemoveDir] |
| E `Saving(Restart)` | P `{Saved, Starting(new)}` [WriteMeta, Spawn] | E `Starting(new)` [Notice, Spawn] |
| E `Saving(Stop)` | P `{Saved, Stopped}` [WriteMeta] | gone [Notice, RemoveDir] |
| E `Saving(Delete)` | gone [RemoveDir] | gone [RemoveDir] |

Every `Spawn` carries the new token, `id.port` and `id.binary`.

Derived, each an exhaustive match:

| | true in |
|---|---|
| `wants_running` | `Starting`; `Ready`; `Stopping` with `Restart`, `Copy{_, Restart}` or `SaveBaseline{Restart}`; `Copying`/`Saving` with `Restart` |
| `doomed` | E `Stopping(Dispose)`; E `Stopping(SaveBaseline{Delete})`; E `Saving(Delete)`; P `Stopping(Delete)`; P `Stopping(Copy{_, Delete})`; P `Copying(_, Delete)` |
| `quit() == Remove` | every ephemeral state; every doomed persistent state |

A doomed browser can only end: no event leads out of the doomed set, and none
emits `Spawn` (coverage test).

`menu()` — `Menu { save: SaveEntry, reset: bool, delete: bool, close: bool,
lock: bool }`, `SaveEntry { Save, Update, Unavailable }`:

| State | `save` | `reset` | `delete` | `close` |
|---|---|---|---|---|
| P `Stopped` | by baseline | `Saved` | yes | no |
| `Starting`, `Ready` | E: `Save`; P: by baseline | P with `Saved` | yes | yes |
| `Stopping`, `Copying`, `Saving` | `Unavailable` | no | not doomed | `wants_running` |

"By baseline": `None` → `Save`, `Saved` → `Update`. `lock` = persistent.
`browsers::confirm(action: UserAction, menu: &Menu) -> Option<Confirm>`
(`UserAction { SaveBaseline, ResetToBaseline, Delete }`, `Confirm { heading,
body, confirm_label, destructive: bool }`): `None` for `Save`, a confirmation
for `Update`, reset and delete.

### Wiring in `src/app.rs`

State: `App.browsers: HashMap<String, BrowserModel>` (by uuid, includes
unlinked and doomed browsers), `App.browser_handles: HashMap<Token, Browser>`
(running Chromiums; replaces `Group.browser: Option<Browser>`, `:422`),
`stopping_panes` from phase 1, `Group.browser_uuid` from phase 2. A browser's
group is the one whose `browser_uuid` names it — none or one.

Messages: `CdpReady { uuid, token, endpoint: Option<CdpEndpoint> }` (`None` →
`Event::CdpTimeout`), `BrowserDied { uuid, token }`, `BrowserStopped { uuid,
token }`, `BrowserCopyDone { uuid, result }`, `BrowserAction(UserAction)` (from
either menu, for the active group; shows the confirmation or goes on),
`BrowserActionConfirmed { uuid, action }`. The phase-1 token check in the
handlers is dropped: `step` ignores stale tokens.

One function, `browser_event(&mut self, uuid: &str, event: Event)`, handles
them all and ends with the usual `save_state()`; there is no `SaveState`
effect:

1. Push the event on a local `VecDeque<Event>`.
2. Pop an event, take the model out of the map, `step`, put the result back
   (or drop it when gone), run the effects in order. A synchronous effect
   pushes its result event (`Spawn` → `Spawned` or `SpawnFailed`). Repeat until
   the queue is empty — a loop, no recursion.
3. If the browser is gone or `doomed()`, clear its group's `browser_uuid`.
4. Refresh the group's tab icon, the menus and `publish_groups`
   (`GroupInfo.cdp` comes from `endpoint()`).

Effect executor (a single `match`, marked for the source check):

| Effect | Does |
|---|---|
| `Spawn` | `Browser::spawn(profile, default_url of the linked group, token, pids, port, binary)`; `Ok` → handle into `browser_handles`, page added to the linked group's host without stealing focus (as `open_browser` does today), CDP poll started, push `Spawned`; `Err` → push `SpawnFailed`. Without a linked group the pane is created but not shown |
| `Stop` | handle out of `browser_handles`, `into_parts`, page removed from the host (`panes_visible` and the front pane are left alone when the model still `wants_running`), pane into `stopping_panes`, `stop_in_background` with `trash = None` |
| `Copy(op)` | worker thread running `browsers::swap_copy`, reports `BrowserCopyDone` |
| `RemoveDir` | `remove_profile_in_background(browser_dir)` (trash rename now, delete on a thread) |
| `WriteMeta` | `browsers::write_meta(dir, &model.meta())`; a failure is a toast, the model goes on |
| `PublishEndpoint` / `UnpublishEndpoint` | `cdp_env_set` / `cdp_env_unset` (`:3842`) for the linked group; nothing without one |
| `Notice` | `show_notice` (`:4601`) for `SpawnFailed` (once per start-up batch, as `browser_restore_error_shown` does), `CopyFailed`, `BinaryChanged`; `show_toast` (`:3558`) for `CdpTimeout` |

Before feeding `Died`, the handler takes the handle for that token out of
`browser_handles` (if it is still there), `reap_dead`s it, removes the page and
closes the pane. `BrowserStopped` closes the pane from `stopping_panes`, then
feeds `Stopped`.

Entry points:

| Today | Phase 3 |
|---|---|
| `toggle_browser` `Spawn` step (`:3725`), `open_browser` (`:4319-4362`), `restore_browser` (`:4103-4137`) | linked → `Event::Start`; not linked → `BrowserModel::create` (new uuid, name and origin from the group), link, run its effects. `browser_key_step`'s `has_browser` becomes "a handle exists" |
| `close_browser` (`:3752-3776`), tab close button (`:538-559`) | `Event::Close` |
| `Msg::BrowserDied` (`:1945-1947`), `poll_browsers` (`:4006`) | iterate `browser_handles`; `Event::Died` |
| `prune_empty_groups` (`:5114-5134`) | `Event::OriginRemoved` to the linked browser, then the link goes with the group |
| `active_group_has_browser()` (header menu visibility, `:1300`) | the active group is linked |
| start-up | `scan` → migration → `load` every meta into `App.browsers` (rewrite where asked) → `plan_links` → prune → maintenance (orphans, sweep) → restores as `Start`/create |

Menus (GTK wiring; what is enabled comes from `menu()`): the header popover
gets three more flat buttons next to "Close browser" (`:1321-1328`). The tab
menu uses `adw::TabView::set_menu_model` with a `gio::SimpleActionGroup` on the
host and `connect_setup_menu` to enable the actions for the Browser page only
(entries `hidden-when = action-disabled`; "Save baseline" and "Update
baseline…" are two entries of which one is enabled). The lock is
`TabPage::set_icon` (`changes-prevent-symbolic`). Confirmations are
`adw::AlertDialog`s built from `Confirm`, like the autostart dialogs
(`response_appearance`, `:6707-6713`).

### Exit path (`quit`)

relm4 does not run `update()` on the way out (`src/app.rs:2473-2475`), so
`Stopped` and `CopyDone` would never arrive. Exit therefore does not go through
`step`. `shutdown`, after `save_state()`:

1. Collects `quit()` for every model.
2. Stops all processes as in phase 1 (`stop_all_at_exit`, covering those held
   by stop workers).
3. Abandons running copies: the worker threads die with the process. A
   baseline or profile is only ever replaced by rename, so either the old or
   the new version is intact; leftovers are handled by the next start's sweep.
4. Renames every `Remove` directory to trash and deletes within `EXIT_BUDGET`.

`state.json` then still links groups to removed ephemeral browsers;
`plan_links` clears that at the next start and the group, having `browser_open`, gets a fresh one.

### Save baseline / reset

Both run in `Copying`/`Saving`, i.e. after a clean stop, on a worker thread:
`browsers::swap_copy(browser_dir, op) -> Result<(), CopyError>`.

1. `copy_profile`: `profile` → `baseline.tmp` (reset: `baseline` →
   `profile.tmp`).
2. Rename the old target to `<target>.old` (if it exists), rename `.tmp` →
   target, delete `.old`.

On failure (e.g. disk full) the `.tmp` is removed and the previous target is
untouched. The restart follows from `CopyDone`; Chromium restores its pages
(`--restore-last-session` is passed on every launch, `src/browser.rs:309`).

**Sweep additions** (`plan_sweep`, phase 3), per browser directory:

| Finding | Step |
|---|---|
| `baseline.tmp`, `profile.tmp` | `RemoveTree` |
| `<target>.old` without `<target>` | `Rename` back (a `.tmp` next to it is removed, the old version wins) |
| `<target>.old` with `<target>` | `RemoveTree(.old)` |
| meta `Ephemeral`, no `baseline/` | `RemoveTree` of the browser directory (after `reap_orphans`), instead of the rows above |
| meta `Ephemeral` with `baseline/` | as persistent (`load` promotes it) |
| meta `Unknown` or unreadable | nothing at all |

An ephemeral browser never has a `baseline.old` (its first save has no old
target), so `load` and the sweep judge `baseline/` from the same scan.

**Copy rules** (`browsers::copy_profile(from, to)`):

- Never follow symlinks; skip `SingletonLock`, `SingletonCookie`,
  `SingletonSocket` and `DevToolsActivePort`.
- Skip regenerable caches: `Cache`, `Code Cache`, `GPUCache`, `GrShaderCache`,
  `GraphiteDawnCache`, `ShaderCache`, `DawnGraphiteCache`, `DawnWebGPUCache`,
  `component_crx_cache`, `extensions_crx_cache` (a `const` list, matched at any
  depth).
- Keep file modes; create directories 0700.

**Binary pinning.** The copy keeps cookies in Chromium's encrypted form; they
decrypt again because the binary and its keyring key are the same.
`resolve_binary` picks the first of `chromium`, `chromium-browser`,
`google-chrome` (`src/browser.rs:23`, `:850-870`), and those do not share a
keyring key. Therefore the binary is pinned per browser by candidate name:
`browser::resolve_pinned_in(pinned: Option<&str>, path: &OsStr) ->
Option<(String, PathBuf)>` returns the pinned candidate if it is on `PATH`,
otherwise the first candidate found; `Spawned { binary }` reports the name
used and `step` records it and emits `BinaryChanged` ("logins saved with
`<from>` will be missing"). Browsers from phase 2 pin on their first start.

### Stable CDP port

Save and reset restart Chromium, and `--remote-debugging-port=0`
(`src/browser.rs:322`) would give it a new port, breaking running agents whose
`KABELSALAT_CDP` was set earlier (`tmux set-environment` only reaches later
processes). So a browser keeps its port for the app session: the first start
uses `0` and `CdpReady` records the port; later `Spawn`s pass it explicitly
(`Browser::spawn` gains `port: Option<u16>`, `None` = `0`). `CdpTimeout`
forgets the port, so the next start falls back to `0` and the env is rewritten
as today.

Limits, documented: another local process can take the port while Chromium
restarts (Chromium then publishes no endpoint → `CdpTimeout` → stopped with a
notice; the next `Alt-2` starts it on a new port), and the browser's WebSocket
path changes on every launch (`browser_ws_path`, `src/browser.rs:793-797`).
Agents connect through the HTTP endpoint (which rediscovers the WebSocket
path) and re-resolve the endpoint with `kabelsalat browser` when a connection
fails.

### Enforcing exhaustiveness

The lifecycle code — the types, `step`, `create`, `load` and the derived
accessors in `src/browsers.rs`, and the effect executor in `src/app.rs` — sits
between marker comments (`// lifecycle:begin` / `// lifecycle:end`). Inside:

- **No catch-all arms.** No `_` arm and no bare-binding arm (`other =>`) in any
  match over `BrowserModel`, `EphemeralLife`, `PersistentLife`, the `After*`
  enums, `CopyOp`, `PersistenceMeta`, `Baseline`, `Event`, `Effect`, `Notice`.
  Or-patterns naming the variants and `..` for struct fields are allowed.
- **One enum per match.** `step` matches on the event, and inside each arm on
  the model and its life — never on a tuple.
- **Only `match` decides.** No `matches!`, `if let`, `while let` or `let …
  else`, on any type.
- **Lints.** `src/browsers.rs` starts with
  `#![deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants, clippy::wildcard_in_or_patterns)]`;
  the executor function in `src/app.rs` carries the same list as `#[deny(…)]`.
  CI runs `cargo clippy -D warnings`. Checked 2026-12-04 with clippy 0.1.98:
  `_ =>`, `other =>` and `A | _ =>` are rejected, also under a function-level
  attribute; `(_, _)` in a tuple match, `matches!` and `if let` are **not**.
- **What clippy misses is rejected by a test.** A unit test reads both marked
  regions (`include_str!`) and fails when a marker is missing or when a region
  contains one of the needles `match (`, `matches!(`, `if let `, `while let `,
  or a line that (trimmed) starts with `let ` and ends with `else {`. The
  needles are assembled with `concat!` from halves and the test lives outside
  the regions, so it does not match itself.
- **Coverage test.** `fn state_index(&BrowserModel) -> usize` and
  `fn event_index(&Event) -> usize` are exhaustive matches without wildcard
  (state index over model kind × baseline × life variant × every `then`
  nesting). A test builds one sample per index, asserts the samples cover every
  index, and runs `step` on **every** (state, event) pair — token events once
  with the matching and once with a stale token, `CopyDone` with `Ok` and
  `Err`. A new variant fails to compile until it has an index and fails the
  test until it has a sample. Checked for every pair:
  - the result equals the transition tables, encoded independently as the
    test's expectation function;
  - `Spawn` only on a transition into `Starting`, with a token not seen before,
    carrying `id.port` and `id.binary`;
  - `Stop` only on a transition into `Stopping`, with that state's token;
  - `Copy` only into `Copying`/`Saving`, with the matching op; never
    `ResetToBaseline` with `Baseline::None`;
  - `RemoveDir` exactly when the result is gone; from a persistent state only
    when the event is `Delete` or the state was doomed;
  - ephemeral never becomes persistent except by `CopyDone(Ok)` in `Saving`;
    persistent never becomes ephemeral;
  - `wants_running` and `doomed` are never both true; a doomed state steps only
    to doomed or gone and never emits `Spawn`;
  - a stale token changes nothing and emits nothing.

### Changes

| Where | Change |
|---|---|
| `src/browsers.rs` | `PersistenceMeta`, `Baseline`, `BrowserMeta.{binary, persistence}`; `Identity`, `BrowserModel` and its enums, `Event`, `Effect`, `Notice`, `CopyError`, `Load`, `QuitAction`, `Menu`, `SaveEntry`, `UserAction`, `Confirm`; `create`, `load`, `step` and accessors; `confirm`; `copy_profile`, `swap_copy`, `CACHE_DIRS`; `plan_sweep` additions (`SweepStep::Rename`); `plan_links` clears links to browsers without a model |
| `src/browser.rs` | `spawn` gains `port: Option<u16>`, `binary: Option<&str>` and reports the candidate name used (`Browser::binary()`); `resolve_pinned_in`; `run_sweep` executes the new steps; `EXIT_BUDGET`, `remove_all_at_exit(dirs, deadline)` |
| `src/app.rs` | "Wiring" above; `Group.browser` (`:422`) removed; `browser_open_desired` (`:6366-6368`) takes `wants_running`; `shutdown` per "Exit path" |
| `src/control.rs`, `src/cli.rs` | none: `kabelsalat browser` keeps printing the snapshot's endpoint or sending `Msg::OpenBrowser` |

Order of work: (1) meta types and `load`; (2) `copy_profile`, `swap_copy`,
sweep additions; (3) `resolve_pinned_in`; (4) markers, lints, source-check
test, `state_index`/`event_index` with the coverage test red; (5) `step` row
by row, each with its named test, until the coverage test is green; (6)
`wants_running`, `doomed`, `quit`, `menu`, `confirm`; (7) `browser.rs` spawn
parameters and exit removal; (8) `app.rs` wiring, menus, dialogs; (9)
documentation.

### Tests

`src/browsers.rs`:

- Meta: round trip of every `PersistenceMeta` variant; missing `baseline`;
  unknown `kind`; `{}` and an unknown baseline value make the meta unreadable;
  a phase-2 meta (no `binary`, no `persistence`) loads.
- `load`: the five rows of its table. `create`: `Ephemeral/Starting`,
  [WriteMeta, Spawn { port: None, binary: None }]; `meta()` of every model
  kind.
- One named test per cell group of the three transition tables (e.g.
  `close_on_a_ready_ephemeral_browser_disposes_it`,
  `start_during_a_save_turns_stay_into_restart`,
  `a_failed_first_save_restarts_the_ephemeral_browser`), then the coverage test.
- `wants_running`, `doomed`, `quit`, `menu` for every state index; `confirm`
  for each action × `SaveEntry`.
- `copy_profile` on a fixture with dangling `Singleton*` symlinks, a symlink to
  a directory, a cache directory at top level and nested, nested files, an
  executable file mode; the target directories are 0700.
- `swap_copy`: first save (no old target); update replaces the baseline; reset
  replaces the profile; a failing copy (unwritable target parent) leaves the
  old target and no `.tmp`.
- `plan_sweep`: every row of the "Sweep additions" table; `Unknown` and
  unreadable metas untouched even with `.tmp` inside.
- `plan_links`: links to an `Unknown` browser and to an `Ephemeral` one
  without baseline are cleared; a link to an `Ephemeral` one with `baseline/`
  is kept.
- Source check: no forbidden needle in the marked regions; both regions found.

`src/browser.rs`:

- `resolve_pinned_in`: pinned present → used; pinned absent → first candidate;
  none pinned → first candidate; nothing on `PATH` → `None`.
- `remove_all_at_exit`: directories are renamed away before any deletion; an
  expired deadline returns with the trash still on disk.

`src/app.rs` (pure helpers): `browser_open_desired` with `wants_running` true /
false / queued for restore.

Manual check (GTK, not unit-testable): log in, Save baseline, restart the app →
still logged in; Reset; Delete; right-click menu on the Browser tab and none on
the Android tab; `kabelsalat browser` during a save.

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
  automatic deletes a persistent profile; the lifecycle markers and their
  rules.
- `2026-07-24-browser-pane-design.md`: note pointing here for the changed
  death rule and profile location.

## Out of scope here

Everything listed under sub-projects 4 and 5 in the overview: sharing browsers
between groups, the global pane host, the `+` menu, naming beyond the group
name, `kabelsalat browser <name>` / `list`, env fan-out across groups.

## Open decisions

The spec is implementable as written; these are the points where it fixes
user-visible behaviour that was not explicitly agreed.

1. **A failed or interrupted first save leaves the browser ephemeral** (as
   specified so far): a copy error restarts it ephemeral, and quitting the app
   during the first copy deletes the profile with the login the user just
   asked to keep. Alternative: "Save baseline" makes the browser persistent
   *at once* (`Persistent { baseline: None }`, meta written before the stop),
   then saves like any persistent browser. A failure or a quit then leaves a
   persistent browser without a baseline — the state migrated browsers are in
   anyway — and `EphemeralLife::Saving`, `EphemeralAfterStop::SaveBaseline`,
   `AfterFirstSave` and `load`'s promote rule disappear. **Recommended:
   the alternative** (safer and a smaller state machine).
2. **CDP timeout stops the browser.** Today a browser that publishes no
   endpoint within 10 s keeps running without one; here it is stopped, and an
   ephemeral one loses its profile. Needed so that a taken port is recovered by
   a restart on a new one. **Recommended: keep as specified**; the alternative
   (leave it running, without an endpoint, until the user closes it) needs a
   `Ready`-without-endpoint state.
3. **A group linked to a browser this version cannot read** (`Unknown` kind
   or corrupt `meta.json`) is unlinked and gets a new ephemeral browser on
   `Alt-2`; the unreadable one stays on disk without UI until sub-project 4.
   Alternative: keep the link and refuse to start with a notice.
   **Recommended: as specified** (never blocks the group, deletes nothing).
4. **While a browser is saved or reset its tab disappears** and returns with
   the restart (a few seconds); no placeholder page. **Recommended: as
   specified** for phases 1–3; a "Saving baseline…" placeholder fits better
   with the global pane host of sub-project 4.
