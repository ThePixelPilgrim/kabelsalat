# Shared Browser Tabs (sub-projects 4–5) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Implement phases 4 and 5 of `docs/superpowers/specs/2026-12-11-shared-browser-tabs-design.md`: one global pane host with a tab strip shared by every group, home browsers, the `+` menu and tab menu, CDP env fan-out, re-homing on prune; then `kabelsalat browser <name>` / `browser list` and the docs.

**Architecture:** Decisions stay pure: naming, home choice, start menu and lifecycle additions in `src/browsers.rs`; pane kinds, selection, key steps, fan-out and restore rules in `src/state.rs`; grammar, snapshot, resolution and dispatch in `src/cli.rs`. `src/app.rs` wires them to one app-wide `PaneHost`.

**Tech Stack:** Rust, relm4/GTK4/libadwaita (`adw::TabView`/`TabBar`), klamottenkiste `WaylandPane`, serde.

**The spec is the authority.** It carries every type, signature, rule table, "Changes" table, "Order of work" and test list. This plan fixes task boundaries and order; it does not repeat the spec's code. An implementer reads the spec sections named in their task in full first. Line references in the spec are to `fb1b172`; locate code by name.

## Global Constraints

- Red-green TDD for every behaviour change (CLAUDE.md): failing test first, watch it fail for the expected reason, then implement.
- Pure modules stay pure (CLAUDE.md "Architecture invariants"); `src/app.rs` is wiring only.
- Lifecycle code stays inside the `// lifecycle:begin` / `// lifecycle:end` fences: no catch-all arms, one enum per match, only `match` decides. The coverage test and `lifecycle_violations` must stay green.
- Nothing automatic ever deletes a persistent profile.
- No new dependencies.
- Every task ends with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` passing and one or more commits on `shared-browsers`. Commit messages: one imperative sentence, no attribution lines. Stage paths explicitly (`git add <path>`).

---

## Phase 4 — Shared tab strip

### Task 1: Naming, home choice, start menu, shared links (`src/browsers.rs`)

**Spec:** "Naming", "Home browsers", "The `+` menu" (types), `plan_links` row of "Changes"; Order of work step 1; the matching `src/browsers.rs` tests.

- [ ] Tests first for `check_name`, `name_base`, `auto_name`, `display_name`, `tab_title`, `home_choice`, `start_menu`, and `a_browser_linked_by_two_groups_stays_linked_by_both`; implement; drop the duplicate-link rule.
- [ ] fmt, clippy, test; commit.

### Task 2: Lifecycle additions (`src/browsers.rs`, inside the fence)

**Spec:** "Lifecycle additions"; Order of work step 2; lifecycle tests.

- [ ] Extend `event_index`/`EVENTS` and the expectation first so the coverage test goes red; add `Event::Rename`, `Event::OriginRemoved { keep }`, `Menu.rename`, `RunState`/`run_state()`, `MenuEntry::Rename`; go row by row to green; named tests.
- [ ] fmt, clippy, test; commit.

### Task 3: Pane kinds, selection, key steps, fan-out, restore rules (`src/state.rs`)

**Spec:** "`PaneKind`", "Selection and visibility rules", "Alt-2", "CDP env fan-out", "Pruning re-homes instead of killing" (`in_use_elsewhere`), "Restore", "Global split" (`SavedState` fields), "Tab menu and markers" (`dot_rgba`); `src/state.rs` tests.

- [ ] Tests first; rework `PaneKind` to `Browser(String) | Android` with `widget_name`/`from_widget_name`; `resolve_selection`, `selection_after_open/close`, `BrowserKeyStep`, `home_groups`, `in_use_elsewhere`, `restore_starts`, `dot_rgba`; `SavedState.browser_split`, `open_browsers`. Where `src/app.rs` no longer compiles against the new `PaneKind`, keep old helpers alive until Task 4 or make the minimal compile fix; the tree must build and test green at the commit.
- [ ] fmt, clippy, test; commit.

### Task 4: Global host, split, selection wiring (`src/app.rs`)

**Spec:** "The global host", "Global split", "Selection and visibility rules", `Group`/`PaneHost`/`App`/`Msg`/`sync_pane_host` rows of "Changes"; Order of work step 4.

- [ ] Pure helpers the wiring needs, test-first (e.g. `settled_area` over the global `has_panes`). Then one `App.panes`, attach/detach in `browser_paned`, global split, `PaneSelected`, per-group `selected`.
- [ ] fmt, clippy, test; commit. Launch the app once: two groups share one strip, selections and split behave.

### Task 5: Homes, CDP fan-out, prune re-homing (`src/app.rs`)

**Spec:** "Home browsers", "CDP env fan-out", "Stopping another group's home", "Pruning re-homes instead of killing", "Alt-2"; Order of work step 5.

- [ ] `start_home(id, interactive)` over `BrowserKeyStep` and `home_choice`; publish/unpublish to every `home_groups` member (remote groups skipped); `prune_empty_groups` sends `OriginRemoved { keep }`.
- [ ] fmt, clippy, test; commit.

### Task 6: `+` menu, tab menu, dialogs, markers (`src/app.rs`)

**Spec:** "The `+` menu" (including the stopped-browser submenu), "Tab menu and markers", header popover; Order of work step 6.

- [ ] `GROUP_PALETTE_RGB` with its CSS-match test first; then `+` end action widget, New browser / Rename dialogs with live `check_name`, per-tab menu via `menu_target`, the stopped-browser submenu, lock indicator, origin dot, home suffix; header popover reduced to the home's CDP.
- [ ] fmt, clippy, test; commit.

### Task 7: Restore and Android in the shared host (`src/app.rs`)

**Spec:** "Restore", "Android in the shared host"; Order of work steps 7–8.

- [ ] `restore_starts` + `PendingStart` in start-up; `open_browsers` written in `save_state`; Android page in the global host, select-when-running-elsewhere, owner prune.
- [ ] fmt, clippy, test; commit.

### Task 8: CLAUDE.md invariant for phase 4

**Spec:** phase 5 "Documentation" (the no-focus invariant text), landed here.

- [ ] Update CLAUDE.md; commit.

---

## Phase 5 — CLI and docs

### Task 9: Grammar, forwarding, snapshot, dispatch (`src/cli.rs`, `src/lib.rs`)

**Spec:** "Grammar", "Snapshot", "Resolution", "Dispatch", "Forwarding"; `src/cli.rs` tests.

- [ ] Tests first; `BrowserCmd`, `parse_browser`, `browser_argv` + `lib.rs` arm, `Snapshot` with `dispatch(&Snapshot)` (mechanical for old arms), `resolve_browser`, `Named`, `List`, help text.
- [ ] fmt, clippy, test; commit.

### Task 10: Control and app wiring (`src/control.rs`, `src/app.rs`)

**Spec:** phase 5 `src/control.rs` and `src/app.rs` rows of "Changes"; `src/control.rs` tests.

- [ ] `publish(Snapshot)`, `request_start_browser`, `StartBrowser` handling; `publish_snapshot`; `Msg::OpenNamedBrowser` → hidden start under the no-focus rules.
- [ ] fmt, clippy, test; commit.

### Task 11: Documentation

**Spec:** phase 5 "Documentation".

- [ ] SKILL.md, README, notes in the older specs; commit.

---

## Final gate

- [ ] Whole-branch code review of phases 4–5 against the spec, fixes applied.
- [ ] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` green; branch pushed; CI green.
- [ ] Launch the app; the spec's manual check lists for phases 4 and 5 are handed to the user.
