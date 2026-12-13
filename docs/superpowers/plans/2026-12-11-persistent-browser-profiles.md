# Persistent Browser Profiles (sub-projects 1–3) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Implement phases 1–3 of `docs/superpowers/specs/2026-12-02-persistent-browser-profiles-design.md`: a clean, non-blocking Chromium stop; a browser identity with its own disk layout; ephemeral vs persistent profiles with Save baseline / Reset / Delete.

**Architecture:** Decisions live in the new pure module `src/browsers.rs` (tokens, meta, scan, migration/sweep/link planning, the `BrowserModel` state machine, profile copy). Processes, signals and worker threads live in `src/browser.rs`. `src/app.rs` only wires events to `BrowserModel::step` and executes its effects.

**Tech Stack:** Rust, relm4/GTK4/libadwaita, klamottenkiste `WaylandPane`, serde/serde_json, `tempfile` in tests.

**The spec is the authority.** It carries every type definition, signature, transition table, per-phase "Changes" table, "Order of work" and named test list. This plan fixes the task boundaries, the order, and what each task must leave green; it does not repeat the spec's code. An implementer reads the spec sections named in their task in full before writing anything. Line references in the spec are to `65fa776`; earlier tasks shift them, so locate code by name.

## Global Constraints

- Red-green TDD for every behaviour change (CLAUDE.md): write the test, run it, watch it fail for the expected reason, then implement. A test that passes on first run must be made to fail first.
- `src/browsers.rs` is pure: no GTK, no signals, no threads; file I/O only below a directory a test passes in.
- `src/app.rs` is wiring only; anything decidable goes into a pure helper with a test.
- No `unwrap`/`expect`/panic on process, lock or file paths in non-test code; a poisoned `LivePids` lock is recovered with `into_inner`.
- Nothing automatic ever deletes a persistent profile.
- Lifecycle code sits between `// lifecycle:begin` / `// lifecycle:end`, with no catch-all arms, one enum per match, and only `match` deciding (spec, "Enforcing exhaustiveness").
- No new dependencies. No changes to `src/control.rs` or `src/cli.rs`.
- Every task ends with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` all passing, and one or more commits on `shared-browsers`. Commit messages: one imperative sentence, no attribution lines.
- Out of scope: everything under sub-projects 4 and 5 of the overview spec.

---

## Phase 1 — Clean stop

### Task 1: `src/browsers.rs` — tokens, lock owner, spawn gate

**Spec:** Phase 1 "Design" (Incarnation token, Stale messages, Orphans), "Tests" → `src/browsers.rs`.

**Files:** Create `src/browsers.rs`; modify `src/lib.rs` (`pub mod browsers;`).

**Produces:**
- `pub struct Token(u64)` (private field; `Debug, Clone, Copy, PartialEq, Eq, Hash`), `pub struct TokenSource` with `new()`/`Default` and `pub fn next(&mut self) -> Token`.
- `pub fn token_current(current: Option<Token>, got: Token) -> bool`
- `pub fn lock_owner(link_target: &str, hostname: &str, proc_root: &Path, profile_paths: &[&Path]) -> Option<u32>`
- `pub enum SpawnGate { Now, Queue }`, `pub fn spawn_gate(maintenance_done: bool) -> SpawnGate`

- [ ] Write the spec's listed tests (`tokens_never_repeat`, the three `token_current` cases, the seven `lock_owner` cases over a fabricated `/proc` root in a `tempfile` dir, the two `spawn_gate` cases); run, see them fail to compile/fail.
- [ ] Implement; run until green.
- [ ] fmt, clippy, full test run; commit.

### Task 2: `src/browser.rs` — process helpers

**Spec:** Phase 1 "Design" (Grace, Pid registry, User close worker, Death, `Drop` never blocks, App exit, Orphans), "Tests" → `src/browser.rs`.

**Files:** Modify `src/browser.rs` (additive; `teardown`, `ProfileDisposition`, `shutdown_all` stay until Task 3 so the tree keeps compiling).

**Consumes:** `browsers::lock_owner`.

**Produces:**
- `pub const BROWSER_STOP_GRACE: Duration` (3 s), replacing `TERM_GRACE`.
- `#[derive(Clone, Default)] pub struct LivePids` (`Arc<Mutex<HashSet<u32>>>`) with `insert`, `remove`, `snapshot`/`is_empty`.
- `pub fn stop_in_background(child: Child, trash: Option<PathBuf>, pids: LivePids, done: impl FnOnce() + Send + 'static)`
- `pub fn reap_dead(child: Child, pids: &LivePids)`
- `pub fn kill_now(child: &mut Child, pids: &LivePids)`
- `pub fn stop_all_at_exit(children: Vec<Child>, pids: &LivePids, grace: Duration)`
- `pub fn reap_orphans(profiles: &[(PathBuf, Vec<PathBuf>)], grace: Duration)` — each entry is a profile directory plus the paths that count as its `--user-data-dir` (phase 2 adds the pre-migration path).

- [ ] Write the spec's listed tests next to the existing `terminate_*` tests, with real child processes; run, see them fail.
- [ ] Implement; green.
- [ ] fmt, clippy, full test run; commit.

### Task 3: `into_parts`, non-blocking `Drop`, and the `app.rs` wiring

**Spec:** Phase 1 "Design" (Taking a browser apart, The pane outlives the process, User close and prune, Death, Stale messages, App exit, Orphans are reaped once), "Changes" table.

**Files:** Modify `src/browser.rs`, `src/app.rs`.

**Consumes:** everything from Tasks 1–2.

**Produces:** `Browser::spawn(…, token: Token, pids: &LivePids)`, `Browser::token()`, `pub struct BrowserParts { pane, child, profile, token }`, `Browser::into_parts(self)`; `Msg::CdpReady(usize, Token, Option<CdpEndpoint>)`, `Msg::BrowserDied(usize, Token)`, `Msg::BrowserStopped(Token)`, `Msg::BrowserMaintenanceDone`; `App.{tokens, live_pids, stopping_panes, browser_maintenance_done}`. Removed: `teardown`, `detach`, `shutdown_all`, `ProfileDisposition`, the fields `torn_down`, `disposition`, `profile_handled`.

- [ ] Any decision that the wiring needs and that is not already covered (e.g. which restores are queued) goes into a pure helper with a failing test first.
- [ ] Apply every row of the phase-1 "Changes" table; `save_state()` moves before the browser stop in `shutdown`.
- [ ] Remove tests of removed functions; keep `terminate_child`, `terminate_children`, `remove_profile_in_background` and their tests.
- [ ] fmt, clippy, full test run; commit. Phase 1 is complete: closing a browser no longer blocks the GTK thread.

---

## Phase 2 — Browser identity and disk layout

### Task 4: `src/browsers.rs` planning functions and `SavedGroup.browser`

**Spec:** Phase 2 "Design" in full, "Tests".

**Files:** Modify `src/browsers.rs`, `src/state.rs`.

**Produces:** `BrowserMeta` (phase-2 fields), `OLD_ROOT`, `ROOT`, `root`, `browser_dir`, `meta_path`, `profile_path`, `write_meta`, `read_meta`, `MetaRead`, `scan`, `Scan`, `ScanEntry`, `GroupRef`, `MigrationStep`, `plan_migration`, `plan_links`, `SweepStep { RemoveTree, RemoveEmptyDir }`, `plan_sweep`; `SavedGroup.browser: Option<String>` with `#[serde(default)]`.

- [ ] In the spec's order of work (meta and paths → `scan` → `plan_sweep` → `plan_migration` → `plan_links` → `SavedGroup.browser`), one red-green cycle per function with the spec's listed tests.
- [ ] fmt, clippy, full test run; commit (one commit per function group is fine).

### Task 5: Phase-2 wiring in `src/browser.rs` and `src/app.rs`

**Spec:** Phase 2 "Lifetime of a browser directory", "Migration" execution rules and failure table, "Links", "Sweep", "Changes" table.

**Files:** Modify `src/browser.rs`, `src/app.rs`.

**Produces:** `Browser::spawn(profile: &Path, default_url, token, pids)` creating `profile/` 0700; `browser::run_sweep(state_dir, &[SweepStep])`; `Group.browser_uuid`; migration executed in `restore_or_fresh` before `prune_empty_groups`; `reap_orphans` over every `<browser>/profile` with `browsers/<migrated_from>` as second path. Removed: `profile_dir`, `profiles_root`, `PROFILES_SUBDIR`, `is_stale_profile`, `sweep_profiles`, `reclaimable_profiles`, `profile_sweep_allowed`, the `uuids_unpersisted` sweep gate, and their tests.

- [ ] `run_sweep` test-first over a `tempfile` tree (trash removed, empty dir removed, non-empty old root left).
- [ ] Execution order of the migration (all `CreateMeta`, links + one state write, renames; undo links when the write fails) goes into a testable helper where it can be separated from GTK; test-first.
- [ ] Wire spawn sites, `close_browser`, `prune_empty_groups`, `save_state` per the lifetime table.
- [ ] fmt, clippy, full test run; commit. Phase 2 is complete: no visible change, profiles under `browser-profiles/<uuid>/profile`.

---

## Phase 3 — Persistence

### Task 6: Meta persistence types, `load`, copy and sweep additions

**Spec:** Phase 3 "Persistence on disk", "Save baseline / reset" (swap_copy, Sweep additions, Copy rules), the matching "Tests" entries.

**Files:** Modify `src/browsers.rs`, `src/browser.rs` (`run_sweep` executes `SweepStep::Rename`).

**Produces:** `PersistenceMeta`, `Baseline`, `BrowserMeta.{binary, persistence}`; `Identity`, `BrowserModel` and its life enums (types only plus `load`, `meta`, `id`), `Load`; `CACHE_DIRS`, `copy_profile(from, to)`, `CopyOp`, `CopyError`, `swap_copy(browser_dir, op)`; `SweepStep::Rename { from, to }` and the phase-3 `plan_sweep` rows; `plan_links` clears links to browsers without a model.

- [ ] Red-green per item with the spec's listed tests (meta variants, `load` rows, `copy_profile` fixture, `swap_copy` cases, sweep rows, `plan_links` additions).
- [ ] fmt, clippy, full test run; commit.

### Task 7: Binary pinning, spawn parameters, bounded exit removal

**Spec:** "Binary pinning", "Stable CDP port", "App exit is bounded", `src/browser.rs` row of the phase-3 "Changes" table and its tests.

**Files:** Modify `src/browser.rs`, and the call sites in `src/app.rs` (pass `None, None` for now).

**Produces:** `resolve_pinned_in(pinned: Option<&str>, path: &OsStr) -> Option<(String, PathBuf)>`; `Browser::spawn(profile, default_url, token, pids, port: Option<u16>, binary: Option<&str>)`; `Browser::binary() -> &str`; `EXIT_BUDGET` (5 s); `remove_all_at_exit(dirs: Vec<PathBuf>, deadline: Instant)`.

- [ ] Red-green with the spec's listed tests; the port/binary argv construction goes into a pure helper so it is testable.
- [ ] fmt, clippy, full test run; commit.

### Task 8: The lifecycle state machine

**Spec:** "Runtime model", "Events and effects", "Transition table" (all three tables), derived accessors, `menu()`, `confirm`, "Enforcing exhaustiveness" in full.

**Files:** Modify `src/browsers.rs`.

**Produces:** `Event`, `Effect`, `Notice`, `QuitAction`, `Menu`, `SaveEntry`, `UserAction`, `Confirm`; `BrowserModel::{create, step, endpoint, wants_running, doomed, quit, menu}`; `confirm(action, &Menu) -> Option<Confirm>`; the `// lifecycle:begin`/`// lifecycle:end` markers and the file-level `#![deny(...)]` lint list.

- [ ] Markers, lints, the source-check test and `state_index`/`event_index` with the coverage test — red.
- [ ] `step` row by row, each row with its named test first, until the coverage test is green. The coverage test's expectation function is written independently of `step`.
- [ ] `wants_running`, `doomed`, `quit`, `menu`, `confirm`, each test-first over every state index.
- [ ] fmt, clippy, full test run; commit (several commits are fine).

### Task 9: Phase-3 wiring, menus and dialogs in `src/app.rs`

**Spec:** "User-visible behaviour", "Wiring in `src/app.rs`" in full, "Exit path (`quit`)", `src/app.rs` row of the "Changes" table.

**Files:** Modify `src/app.rs`.

**Produces:** `App.browsers`, `App.browser_handles`; `browser_event(uuid, event)` with the effect executor between lifecycle markers carrying the `#[deny(...)]` list (the source-check test of Task 8 covers this region too); the reshaped `Msg` variants, `BrowserAction`, `BrowserActionConfirmed`, `BrowserCopyDone`; `Group.browser` removed; `browser_open_desired` on `wants_running`; header popover entries, tab context menu, lock icon, `adw::AlertDialog` confirmations; `shutdown` per the exit path.

- [ ] `browser_open_desired` tests (true / false / queued for restore) first; any other decision the wiring needs as a pure helper, test-first.
- [ ] Wire start-up (`scan` → migration → `load` → `plan_links` → prune → maintenance → restores), entry points, executor, menus, dialogs, exit.
- [ ] fmt, clippy, full test run; commit.
- [ ] Launch the built app once to confirm it starts and a browser pane opens and closes; the spec's manual check list (log in, Save baseline, restart, Reset, Delete) is handed to the user.

### Task 10: Documentation

**Spec:** "Documentation (with phase 3)".

**Files:** Modify `skills/kabelsalat/SKILL.md`, `README.md`, `CLAUDE.md`, `docs/superpowers/specs/2026-07-24-browser-pane-design.md`.

- [ ] Apply the four bullet points of the spec's documentation section.
- [ ] Commit.

---

## Final gate

- [ ] Whole-branch code review against the spec (`git diff main...shared-browsers`), fixes applied.
- [ ] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` green; branch pushed; CI run green.
