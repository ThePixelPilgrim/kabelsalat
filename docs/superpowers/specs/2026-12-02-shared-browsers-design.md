# Shared, named browsers with persistent logins — overview

Decouple browsers from groups. A browser becomes a global, named Chromium
instance with its own profile and an origin group. Every group shows every
running browser as a tab in one global pane area and remembers which tab it has
selected; every group's agents can use every browser. A browser is ephemeral by
default and becomes persistent when the user saves a baseline after logging in.

This document records the decisions and splits the work into five
sub-projects. Each has its own spec → plan → implementation cycle and leaves
`main` working. Sub-projects 1–3 are specified in
`2026-12-02-persistent-browser-profiles-design.md`; 4 and 5 in
`2026-12-11-shared-browser-tabs-design.md`.

Supersedes the ownership and lifecycle parts of
`2026-07-24-browser-pane-design.md` once sub-project 4 lands.

> **Status (2026-12-11):** All five sub-projects are specified and
> implemented: 1–3 in `2026-12-02-persistent-browser-profiles-design.md`, 4
> and 5 in `2026-12-11-shared-browser-tabs-design.md`, each with
> implementation notes at its end. Every item of "Carried over to
> sub-projects 4 and 5" below is resolved there (its section "Carried-over
> items, resolved"). One decision changed: the global host is not
> reparented on a group switch. It is attached to and detached from the one
> pane slot, and its pages never leave it.

## Decisions (agreed with the user, 2026-12-02)

- **Unit.** One kabelsalat browser tab is one Chromium instance with its own
  profile (cookies, logins) and its own CDP endpoint. Chromium's page tabs stay
  inside Chromium.
- **Ownership.** Browsers are global. Each has a name and an origin group
  (the group it was created in). A name given or changed in the app is unique
  (`check_name`); names of browsers from before sub-project 4 may be empty or
  duplicated and are never rewritten (shared tabs spec, decision 6), so such a
  browser is reached by its uuid. Any group and any group's agents may use any
  browser.
- **Tab strip.** Identical in every group: one tab per running browser. Each
  group remembers its selected tab; a group switch shows that group's selection.
  A `+` menu starts stopped persistent browsers of any group and creates new
  ones.
- **Global pane area.** One pane host for the whole app (one tab view holding
  every browser page and the Android page). On a group switch the whole host is
  reparented into the visible group's layout and the group's selected page is
  chosen. The split width is global, identical in every group. Per group remain
  only: whether the area is visible (`Alt-2`) and which tab is selected.
- **Ephemeral vs persistent.** Every browser starts with an empty profile and is
  ephemeral: stopping it discards the profile. "Save baseline" snapshots the
  profile (with its logins) and makes the browser persistent. A persistent
  browser restarts from its continuing profile; "Reset to baseline" and "Delete
  completely" are two separate, explicit actions.
- **Snapshot mechanism.** Copy the profile directory while Chromium is cleanly
  stopped (complete: cookies, IndexedDB, localStorage, service workers; cookies
  stay Chromium-encrypted). Not a CDP cookie export.
- **Agents.** `KABELSALAT_CDP` points to the group's home browser. Any browser
  is reachable by name through the CLI. Saving, resetting and deleting
  baselines is not available from the CLI.
- **Skills and docs** are updated with the feature (`skills/kabelsalat/SKILL.md`,
  `README.md`, `CLAUDE.md`).

## Sub-projects

1. **Clean stop.** Stop Chromium off the GTK thread with a real grace period;
   detect and end orphaned Chromium holding a profile lock. No visible change.
2. **Browser identity and disk layout.** A browser registry in a pure
   `src/browsers.rs`, profiles keyed by browser uuid under a new root
   `browser-profiles/`, a meta-first idempotent migration, a guarded sweep.
   Still one browser per group, no visible change.
3. **Persistence.** Ephemeral vs persistent, save baseline / reset / delete on
   the existing single browser tab, a per-browser lifecycle state machine, copy
   on a worker thread, a stable CDP port per browser and session. Delivers the
   main goal: logins that survive.
4. **Shared tab strip.** The global pane host (browsers + Android), per-group
   selection and visibility, reparenting, global split, `+` menu, tab menu,
   naming, home browsers, env fan-out to every group whose home a browser is.
5. **CLI and docs.** `kabelsalat browser <name>`, `kabelsalat browser list`,
   forwarding in `src/lib.rs`, the control snapshot; SKILL, README, CLAUDE.md
   invariants, notes in the older specs.

## Carried over to sub-projects 4 and 5 (from the 2026-12-02 review)

- `AdwTabPage:child` is construct-only; the global host must own each page
  exactly once. `PaneKind` becomes `Browser(uuid) | Android`; `front_pane`,
  `browser_key_step`, `front_after_open/close`, `quiet_open_visible` and
  `PaneKind::other()` in `src/state.rs` assume one browser page and must be
  reworked.
- Reparenting a `WaylandPane` into a different parent is supported by
  klamottenkiste (compositor lives from `constructed()` to `dispose()`), but no
  test does it yet.
- Hidden browsers are not throttled (frame callbacks keep running); N running
  browsers cost N times. Decide whether to pause unselected pages.
- `KABELSALAT_CDP` (home browser) may differ from the tab the user is looking
  at. Mark the home tab and document it.
- CDP env must fan out to every group whose home a browser is, on ready and on
  stop. Stopping group A's home browser from group B needs defined effects on
  A's env and selection.
- CLI: the snapshot-based CLI cannot print an endpoint for a browser that is
  still starting; `src/lib.rs` drops the name when forwarding; group names match
  exactly, not case-insensitively; `<name>` with `-g` is a usage error; names
  must not start with `-` or contain tabs/newlines; `list` is tab-separated like
  `groups` and prints the uuid, which is accepted as a selector.
- Automatic naming: group names may be empty or duplicated; one pure
  `auto_name`, and adopt a stopped persistent browser of that name as home
  rather than creating `web 2`.
- An ephemeral browser in use by group B must not die because its origin
  group A was pruned: re-home it to "no group" while it is displayed.
- Remote groups keep a local home browser without `KABELSALAT_CDP`, as today.
- Group rename does not rename browsers; document it.
- CLAUDE.md's no-focus invariant ("`browser` touches only the named group's
  pane") changes with the global host.
