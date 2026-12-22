# CLAUDE.md

This file provides guidance to Claude Code when working with code in this repository.

# Instructions for Claude

- Never expose the user's email address in User-Agent strings or other outgoing request headers; use a neutral identifier instead.
- Investigations / codebase exploration must always be run in subagents using the `opus` or `sonnet` model (pass a `model` override to the Agent tool), never on the default/session model.

## Methodology

- Red-green TDD for every behaviour change: write the failing test first, run
  it and watch it fail for the expected reason, then write the minimal code
  that makes it pass, then refactor with the tests green. No implementation
  before its failing test; a test that passes on first run proves nothing and
  needs to be made to fail first.
- Logic that is hard to test under this rule belongs in the pure modules
  (`src/state.rs`, `src/cli.rs`, `src/claude.rs`, `src/tmuxctl.rs`,
  `src/browsers.rs`) behind
  parameters that tests can fabricate (a directory, an output string, a
  `/proc` root), not in `src/app.rs`.
- The GTK layer in `src/app.rs` is the one untested exception: keep it to
  wiring, so the behaviour it wires is covered elsewhere.

## Build & verify

- `cargo build` needs system dev headers, not just Rust: GTK 4.18+, libadwaita 1.5+, VTE 0.82+ (Fedora: `gtk4-devel libadwaita-devel vte291-gtk4-devel`). A build failure in the `gtk4`/`vte4` sys crates usually means a missing header, not a code bug.
- CI (`.github/workflows/ci.yml`, Fedora container) runs `cargo fmt --check`, `cargo clippy -D warnings` and `cargo test` on every push. Run them yourself before claiming work is done; where the GTK/VTE headers are missing locally, push and check the CI run instead.
- Tests are unit tests in a `mod tests` at the end of each module: the pure modules (`src/state.rs`, `src/cli.rs`, `src/claude.rs`, `src/tmuxctl.rs`, `src/remote.rs`, `src/remote_worker.rs`, `src/autostart.rs`, `src/restart.rs`, `src/android.rs`, `src/browser.rs`, `src/browsers.rs`, `src/control.rs`, `src/overview/{model,layout,tagger,issues}.rs`) and the pure helpers of `src/app.rs`; `src/overview/canvas.rs` has none. Single test: `cargo test <name>`.

## Architecture invariants

- `src/state.rs` is pure logic — serde structs, persistence, and reconciliation planning. No GTK and no tmux calls belong here; it is what keeps the logic testable.
- `src/tmuxctl.rs` never panics: every fallible path returns `Result`. No `unwrap`/`expect` on tmux interaction.
- `src/app.rs` is the relm4 component holding all GUI state and side effects.
- The app must keep working when tmux is missing or older than 3.2 — it degrades to plain shells without session survival rather than erroring out.
- `src/cli.rs` is pure logic — argv parsing, group and browser resolution,
  and the decision of what an invocation prints and exits with. No GTK, no
  gio, no tmux, no I/O; it is where the CLI's unit tests live.
  `src/control.rs` holds the gio glue and the snapshot of groups and browsers
  the command-line handler reads.
- `src/browsers.rs` is pure logic — incarnation tokens, `meta.json`, the scan
  of `browser-profiles/`, migration/sweep/link planning, the `BrowserModel`
  state machine and the profile copy. No GTK, no signals, no threads; file I/O
  only below a directory a test passes in. Processes, signals and worker
  threads live in `src/browser.rs`; `src/app.rs` only executes the effects the
  model returns.
- Lifecycle code is fenced by `// lifecycle:begin` / `// lifecycle:end` in
  `src/browsers.rs` and around the effect executor in `src/app.rs`. Inside:
  no catch-all arms (no `_`, no bare-binding arm), one enum per match, and
  only `match` decides — no plain `if`/`else`, `matches!`, `if let`,
  `while let`, `let … else` or let-chains. Clippy lints deny the catch-alls;
  a test runs `browsers::lifecycle_violations` over both files, which
  rejects tuple matches, those needles and any `if`/`else` keyword on a code
  line. It is a line-based tripwire, not a proof.
- A CLI-created tab must not steal focus: no activate, no window raise, no
  active-group change, and no change to a group's selected pane. `kabelsalat
  browser` and `kabelsalat android` are the two commands that touch the
  shared pane host. `browser [-g G]` starts G's home browser and shows the
  area only when G is active and the host was empty; `browser <name>`
  starts a stopped browser and changes no group's area; neither selects a
  page in a group that has a selection. `android` forwards control-socket
  commands to the Android pane of the named group, which must own it.
  `kabelsalat overview root` and `kabelsalat overview issues` touch no pane
  and never change a group's overview mode, the active group or focus; the
  user flips "Terminals | Overview" in the header bar themselves.
  `kabelsalat restart` is the one exception to the inert rule: it asks for
  exactly the primary menu's restart, which creates the window anew.
- Browser and Android pages live in one app-wide pane host (`App.panes`)
  with one tab strip and one split width; per group only `selected`,
  `panes_visible` and the home link remain. Pane selection and visibility
  rules are in `src/state.rs`; naming, home choice and the `+` / header
  start menu are in `src/browsers.rs`.
- `src/overview/{model,layout,tagger,issues}.rs` are pure and unit-tested —
  frontmatter parsing and the node graph, layout and tiers, the tagger's
  watermark/significance/prompt/response rules and config, issue derivation
  and the Resolve prompt — over data a test can fabricate (file texts,
  transcript text, a config string). `src/overview/canvas.rs` is GTK wiring
  like `src/app.rs`, which owns the toggle, the per-group mode, the file
  monitors, tagger scheduling and `tmux set-environment`. Tab ↔ node links
  are inferred by the tagger and live in the tab's tmux environment only:
  never in the repository, never in `state.json`.
- Nothing reads an overview root or a claude transcript on the GTK thread:
  `model::load_root` and `tagger::input` run on worker threads spawned from
  `src/app.rs`, which only installs their results (`Msg::OverviewLoaded`,
  `Msg::TaggerDone`) and creates the file monitors. A stale load result (the
  group's root or load token changed meanwhile) is dropped.
- `src/restart.rs` is pure over the facts it is handed (the binary's
  fingerprint, the text of niri's replies, a handoff file below a directory a
  test passes in) plus thin runners for `stat`, niri's socket and `exec`. No
  GTK. `src/app.rs` owns the timer, the button and the window calls;
  `src/lib.rs` execs after the main loop has returned, so a restart always
  goes through the ordinary `shutdown`. Nothing waits on niri on the GTK
  thread after start-up: `niri_restore` runs on a worker thread.
- `src/autostart.rs` is pure over the facts it is handed (unit text, status
  classification, dialog responses) plus thin `systemctl --user` runners;
  `src/resume.rs` is the `kabelsalat resume` glue and never writes
  `state.json` — the GUI stays the state file's single writer.

## Runtime facts

- State: `$XDG_STATE_HOME/kabelsalat/state.json` (fallback `~/.local/state`), written atomically.
- Browser profiles: `$XDG_STATE_HOME/kabelsalat/browser-profiles/<browser-uuid>/{meta.json,profile/,baseline/}`. `meta.json` is the browser's source of truth (name, origin group, persistence, baseline); `state.json` only links a group to a browser uuid. An ephemeral browser's directory is deleted when it stops; a persistent one is kept. `SavedGroup.browser` is the group's home browser and may be shared by several groups; `SavedState.open_browsers` (open tabs in strip order) and `SavedState.browser_split` are global. A group rename does not rename browsers.
- Nothing automatic deletes a persistent profile: only the user's "Delete completely" does. The start-up sweep reads `meta.json`, never `state.json`, so a corrupt or missing `state.json` cannot cost a profile.
- Private tmux server socket: `$XDG_RUNTIME_DIR/kabelsalat/tmux.sock`, launched under `systemd-run --user --scope --collect`. Full logout survival additionally needs `loginctl enable-linger`.
- Boot resume (opt-in, from the primary menu): `$XDG_CONFIG_HOME/systemd/user/kabelsalat-resume.service`, a oneshot running `kabelsalat resume`, which recreates the claude sessions of saved tabs on the tmux server without a GUI. Its state is read from the system (file, `is-enabled`, lingering), never persisted.
- Restart offer: the binary's path and fingerprint are taken at start-up and compared every few seconds; a replacement that looked the same twice in a row shows the header-bar "Restart" button. The restart is an `exec` in place (same pid). The window's size, state and niri placement cross in `$XDG_RUNTIME_DIR/kabelsalat/restart.json`, written before the exec and read and removed once by the new process, which ignores a file written for another pid. The sidebar width and each group's selected pane are in `state.json` (`sidebar_width`, `SavedGroup.selected`: `"android"` or `{"browser": "<uuid>"}`) and apply to every start; a saved selection is applied only when its page comes back with the restore (`state::restored_selection`). 0.9.0's `android_front: true` is still read as "Android selected" and no longer written.
- Overview: a group's root and mode are in `state.json` (`overview_root`, `overview_mode`); the node files are the repository's own, documented in `skills/kabelsalat/overview-format.md`. Tagger config: `$XDG_CONFIG_HOME/kabelsalat/overview.json` (`tagger_command` argv, `roles`), missing file = defaults. Per-tab tags live on the tab's tmux session as `KABELSALAT_LINKS` (JSON: links, activity, topic) and `KABELSALAT_TAG_MARK` (`<uuid>:<offset>` or `title:<title>`); without tmux they are in memory only.

## Licensing

- The app on `main` is MIT.
