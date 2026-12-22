# Shared browser tabs, CLI and docs (sub-projects 4–5)

Sub-projects 4 and 5 of `2026-12-02-shared-browsers-design.md`. Phase 4 makes
browsers global: one pane host for the whole app, one tab per running browser
(plus Android) in every group, a `+` menu, a tab menu with Rename, home
browsers, and CDP env fan-out. Phase 5 adds `kabelsalat browser <name>` and
`kabelsalat browser list` and updates the documentation. Each phase lands on
its own and leaves `main` working.

The decisions in the overview are binding and are not repeated as open
questions. Every item of its list "Carried over to sub-projects 4 and 5" is
resolved below; the index at the end maps each one to its section. Choices
the user did not make are listed under "Decided by the spec author (review)".

File and line references are to `shared-browsers` at `fb1b172`. `src/` is
still changing while phases 1–3 are reviewed, so functions are named and line
numbers are only a guide.

## Principles

- Everything from `2026-12-02-persistent-browser-profiles-design.md` stays in
  force. Nothing automatic deletes a persistent profile. `meta.json` is the
  browser's source of truth. Lifecycle code stays fenced, exhaustive and free
  of catch-all arms.
- **A browser is global, and a group only points at browsers.** A group keeps
  three things about browsers:
  - its *home* browser, `SavedGroup.browser`, which is what its agents get;
  - its *selection*, the tab it shows (saved, restored only when that tab
    comes back; decision 9 as amended 2026-12-22);
  - whether its pane area is visible (`Alt-2`).

  No group owns a browser's runtime.
- **One host, each page once.** Every browser page and the Android page live in
  one `adw::TabView` for the whole app. A page is created when its process
  starts and closed when it stops. It never moves to another tab view.
- **Where the code goes** (CLAUDE.md):
  - Naming, home choice, menus, selection and visibility rules, restore
    planning, and CLI parsing and decisions are pure, in `src/browsers.rs`,
    `src/state.rs` and `src/cli.rs`.
  - `src/app.rs` only wires.

## Phase 4 — Shared tab strip

### Problem

- **One host per group, one browser page per host.**
  - `struct PaneHost` (`src/app.rs:519-530`) lives in every `Group` (`:446`) and
    holds at most one page per `PaneKind`.
  - `PaneKind { Browser, Android }` (`src/state.rs:705`) cannot name a second
    browser.
  - `PaneKind::other()`, `front_after_open`, `front_after_close`,
    `quiet_open_visible` and `browser_key_step` (`src/state.rs:736-823`) assume
    exactly two possible pages.
  - `AdwTabPage:child` is construct-only, so a page cannot be moved between
    the hosts of two groups.
- **A browser belongs to one group.**
  - `browser_group(uuid)` (`src/app.rs:4292`) returns at most one group.
  - `exec_publish_endpoint` / `exec_unpublish_endpoint` (`:4423`, `:4435`) set
    the env of that group only.
  - `plan_links` (`src/browsers.rs:461`) clears every link to a browser that an
    earlier group already links.
- **Stopped persistent browsers have no UI.** One whose group was pruned
  cannot be started or deleted at all. The phase-3 interim accepted this.
- **Pruning ends browsers.** `prune_empty_groups` (`src/app.rs:5829`) sends
  `OriginRemoved`, which stops an ephemeral browser and deletes it, and stops a
  running persistent one. Once browsers are shared, another group may be
  using that browser.
- **Naming.** A new browser is named `group.name` (`start_group_browser`,
  `src/app.rs:4115`). That name may be empty or a duplicate, and nothing
  checks it.
- **Split width and selection are per group.** The split is
  `Group.browser_split` (`:448`, saved per group in `save_state`). The front
  pane is `Group.front_pane` (`:443`).
- **Tab menu actions.** The tab menu and the header popover (`:1431-1492`) act
  on "the active group's browser", not on the tab that was clicked.

### Design

#### Terms

- **Pages.** The global host's pages are the running browsers (one page per
  browser handle) and Android, if it runs. A *starting* browser already has a
  page: `exec_spawn` adds it synchronously.
- **Home.** `Group.browser_uuid` / `SavedGroup.browser`.
  - Several groups may have the same home.
  - A home may be stopped (persistent).
  - A home is cleared when its browser is gone or doomed (as today in
    `browser_run`).
- **Selection.** `Group.selected: Option<PaneKind>`. It replaces
  `front_pane`. `None` means "no explicit choice". Saved as
  `SavedGroup.selected` since 2026-12-22 (decision 9).
- **Area.** `Group.panes_visible`, as today.

#### `PaneKind`

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PaneKind { Browser(String), Android }   // Browser(browser uuid)
```

- `widget_name()` returns `String`: `pane-browser:<uuid>` / `pane-android`.
- `from_widget_name` parses that back.
- `title()` and `other()` are removed. The tab title comes from the browser's
  name (`tab_title`, below), and there is no "other" pane any more.
- `PaneKind` is `Clone`, not `Copy`.

#### The global host

- `App.panes: PaneHost` replaces `Group.panes`. `PaneHost::new(input)` takes no
  group id.
- `PaneHost.pages: RefCell<Vec<(PaneKind, adw::TabPage)>>` is keyed by the new
  `PaneKind`. `add(kind, widget, position: Option<u32>)`, `remove(&kind)`,
  `select(&kind)` and `page(&kind)` take a kind by reference. `add` uses
  `TabView::insert` at `position` (clamped), or `append` when there is none.
- **Attach / detach replaces reparenting.** `browser_paned` (`src/app.rs:741`)
  is already one app-wide widget; only its end child changed per group. The
  global host's `root` is its end child exactly when the active group's area is
  visible and the host has a page. Otherwise the end child is `NONE`.
  - The host is never put into another parent. The open item "reparent a
    `WaylandPane` into a different parent" therefore does not arise. Detaching
    and re-attaching into the same slot is what `sync_pane_host` already does
    today on every group switch.
  - The pages themselves never leave the tab view.
- **Switching between two groups whose areas are both visible** keeps the host
  attached. Only the selected page changes.
- **`sync_pane_host`** does the following:
  1. `refresh_cdp_menu`.
  2. Computes `want = active group's panes_visible && !panes.is_empty()`.
  3. Attaches or detaches the host. On attach it calls `apply_browser_split(
     App.browser_split)`; on detach it reads the position back into
     `App.browser_split`.
  4. Under `syncing`, selects `state::resolve_selection(active.selected,
     active.home, &pages)`. A `None` result leaves the view alone.
  5. Retitles the pages (home marking, below).
  6. `sync_overview`.

  The per-group loop `for group in &self.groups { group.panes.select(…) }` is
  gone.
- **`PaneSelected(kind)`** (was `PaneSelected(usize, PaneKind)`) is sent by
  `connect_selected_page_notify` unless `syncing` is set. It sets the active
  group's `selected = Some(kind)`.
- **Tab close button** (`connect_close_page`):
  - `Browser(uuid)` sends `Msg::CloseBrowser { uuid }`.
  - `Android` sends `Msg::StopAndroid`.
  - The close is refused in the view, as today.

#### Global split

- `App.browser_split: f64` replaces `Group.browser_split`.
- `SavedState` gains `#[serde(default)] browser_split: Option<f64>`.
  - On load, `None` (a pre-phase-4 file) takes the saved active group's
    `browser_split`.
  - `save_state` writes the global value both to `SavedState.browser_split` and
    to every `SavedGroup.browser_split`, so a downgrade keeps the width.
- `on_browser_split_changed` writes `App.browser_split` while the host is
  attached.

#### Selection and visibility rules (pure, `src/state.rs`)

```rust
/// The page a group shows: its selection if open, else its home if open,
/// else the first page; None for an empty host.
pub fn resolve_selection(selected: Option<&PaneKind>, home: Option<&str>,
                         pages: &[PaneKind]) -> Option<PaneKind>;

/// After `opened` joined the host. The acting group of an interactive
/// open (`+`, Alt-2, Alt-3, a tab click) selects it. Every other group, and
/// any quiet open (CLI, restore, a restart after save/reset), keeps its
/// selection, or takes `opened` when it had none.
pub fn selection_after_open(selected: Option<PaneKind>, opened: &PaneKind,
                            interactive: bool) -> Option<PaneKind>;

/// After `closed` left the host. A selection of `closed` is dropped, unless
/// the page comes back (the model still `wants_running`: a save or reset
/// restart).
pub fn selection_after_close(selected: Option<PaneKind>, closed: &PaneKind,
                             coming_back: bool) -> Option<PaneKind>;
```

- **Opening a page** applies `selection_after_open` to the acting group
  (`interactive`) and, quietly, to the opened browser's home groups (for
  Android: its owner). Other groups keep `None` and resolve through
  `resolve_selection` (home, else first page). Applying it to every group
  would let the first page restored at start-up become every group's
  selection instead of its own home. (Implementation note, 2026-12-11.)
- **Closing a page** applies `selection_after_close` to every group.
- **Area visibility after a quiet open.** `quiet_open_visible(panes_visible,
  group_active, other_open)` keeps its body and meaning, but now only for the
  acting group of `kabelsalat browser [-g G]`. `other_open` is "the global host
  has a page".
  - No other group's visibility changes on any open.
  - A page that joins a host already visible in the active group is seen
    there, as a quiet open into a visible area is today.
- **`settled_area`** (`src/app.rs:7113`) keeps its body. After every
  `browser_run` it is applied to every group, not just one:
  - `has_panes` is "the global host has a page";
  - `wants_running` is "the group's home or selected browser wants to run";
  - `queued` is "a start for this group is queued".

  It still never shows a hidden area.
- **Restart slots.** When a page is removed while its model still
  `wants_running`, its index is kept in `App.restart_slots: HashMap<String,
  u32>`. The next `add` of that uuid inserts there and drops the entry. A save
  or reset therefore brings the tab back in place, still selected wherever it
  was selected. An entry is also dropped when the model becomes gone or doomed.

#### Alt-2

```rust
pub enum HomeFact { Page, Restarting, Stopped, None }
pub struct BrowserKeyFacts {
    pub home: HomeFact,        // the active group's home browser
    pub queued: bool,          // a home start for the group waits for maintenance
    pub panes_visible: bool,
    pub has_panes: bool,       // the global host has a page
}
pub enum BrowserKeyStep { Hide, Select, Show, Start, Create }
pub fn browser_key_step(facts: BrowserKeyFacts) -> BrowserKeyStep;
```

`HomeFact` is derived in the app:

| `HomeFact` | Home browser |
|---|---|
| `Page` | has a handle |
| `Restarting` | `wants_running` and no handle |
| `Stopped` | linked, a model, does not want to run, not doomed |
| `None` | no link |

| Facts | Step | Wiring |
|---|---|---|
| `panes_visible && (has_panes \|\| queued)` | `Hide` | as today (cancel the queued start, hide) |
| else `Page` | `Select` | `selected = home`, area visible |
| else `Restarting` | `Show` | `selected = home`, area visible, no start |
| else `Stopped` | `Start` | `selected = home`, area visible, `Event::Start` (behind `spawn_gate`) |
| else `None` | `Create` | `selected = home-to-be`, area visible, `home_choice` → adopt and `Start`, or `create` (behind `spawn_gate`) |

`queued` is any start queued behind start-up maintenance that serves the
group: its home's, or one of the page it selected (a queued "New browser…" or
a `+` Start), so an empty area waiting for its selected page hides on `Alt-2`
like one waiting for its home (`BrowserKeyFacts::new`, `selection_queued`;
amended 2026-12-22).

`Alt-2` always shows the area *with the home browser selected*, whatever was
selected before. `focus_panes_or_terminal` follows, as today.

#### Home browsers

- **Choosing a home** (pure, `src/browsers.rs`) happens when a group without a
  home needs one, i.e. on `Alt-2` `Create`, `kabelsalat browser -g G` and
  restore.

  ```rust
  pub struct HomeCandidate { pub uuid: String, pub name: String,
                             pub persistent: bool, pub doomed: bool }
  pub enum HomeChoice { Adopt(String), Create(String) }
  pub fn home_choice(group_name: &str, browsers: &[HomeCandidate]) -> HomeChoice;
  ```

  - With `base = name_base(group_name)` (below), the first persistent,
    non-doomed browser whose name equals `base` exactly is adopted, whether
    it runs or not.
  - A group without a real name (empty, blank, dashes only or reserved,
    where `name_base` falls back to `browser`) never adopts: it always gets
    `Create(auto_name("browser", all names))`, a new ephemeral browser.
    New groups start with an empty name, so adopting would hand one
    persistent `browser`'s saved logins to every unnamed group.
  - Otherwise `Create(auto_name(base, all names))`.
  - The app passes the candidates sorted by uuid, so the choice is
    deterministic.
  - An ephemeral browser is never adopted. It could vanish under a second
    group on close.
- **Adopting** sets `browser_uuid`. For a stopped browser it then sends
  `Event::Start`. For a running one it calls `cdp_env_set` at once (Ready) or
  waits for its `PublishEndpoint` (Starting).
- **Creating** works as `start_group_browser` today. `Identity.name` is the
  chosen name and `origin_group` is the group.
- **Several groups may share a home.** Adoption by name makes this possible,
  e.g. two groups named `web`.
  - `plan_links` drops its "first group keeps the browser" rule. It still
    clears links to missing, unreadable and model-less browsers.
  - The test `a_browser_linked_twice_stays_with_the_first_group` becomes
    `a_browser_linked_by_two_groups_stays_linked_by_both`.
  - `SavedGroup.browser` is therefore **not** unique.
- **Only the home's start makes a browser a home.** Starting a browser from
  `+` (even one whose origin is this group) and creating one with "New
  browser…" do not change any group's home.
- **Marking the home tab.**
  - In the active group, the home browser's tab is titled
    `browsers::tab_title(name, home: true)` = `"<name> · home"`, with the
    tooltip "This group's browser: its terminals' KABELSALAT_CDP points here".
  - Every other browser tab is titled `<name>`, and a browser with an empty
    name shows `browser <uuid[..8]>` (`display_name`).
  - Titles are recomputed in `sync_pane_host`, so they follow group switches.
  - A remote group's tooltip says that its terminals do not receive the
    endpoint.

#### CDP env fan-out

- `state::home_groups(homes: &[(usize, Option<&str>)], uuid: &str) -> Vec<usize>`
  replaces `browser_group`.
- `exec_publish_endpoint` calls `cdp_env_set` for every group in it.
  `exec_unpublish_endpoint` calls `cdp_env_unset` for every group in it.
  Remote groups are still skipped inside `cdp_env_set` / `cdp_env_unset`, so a
  remote group keeps a local home browser without `KABELSALAT_CDP`, as today.
- When a group's home changes (adopted, created, or cleared because the browser
  is gone or doomed), that group's env is set from the new home's endpoint, or
  unset. `session_env_refresh` and `group_env_pairs` already read
  `group_cdp_url`, which follows the home.
- `GroupInfo.cdp` in the CLI snapshot stays the home's endpoint.

#### Stopping another group's home

A tab's close button or its menu's "Close browser" works from any group and
stops that browser (`Event::Close`), whoever's home it is. For a group A whose
home it is, when B closes it:

| Home is | Effects on A |
|---|---|
| persistent | env unset (`UnpublishEndpoint` fans out); home kept (stopped); A's selection of it dropped; A's area settled; A's next `Alt-2` or `kabelsalat browser -g A` restarts it |
| ephemeral | env unset; home cleared (gone); selection dropped; area settled; A's next `Alt-2` or `kabelsalat browser -g A` chooses a new home (`home_choice`) |

There is no confirmation: closing is not destructive for a persistent browser,
and an ephemeral one is meant to be thrown away.

#### Pruning re-homes instead of killing

`Event::OriginRemoved` becomes `OriginRemoved { keep: bool }`.
`prune_empty_groups` computes `keep` for each browser whose `origin_group` is
the pruned group, over the groups that remain:

```rust
/// Whether a remaining group uses `uuid`: as its home or as its selection.
pub fn in_use_elsewhere(uuid: &str, groups: &[(Option<&str>, Option<&PaneKind>)]) -> bool;
```

- `OriginRemoved` now goes to every browser whose `origin_group` is the pruned
  group, not only to its home. The browser's origin is what is gone.
- The pruned group's link goes with it, as today.
- The fresh-start path (`linked_browsers` in `restore_or_fresh`, `fb1b172`)
  sends `OriginRemoved { keep: false }`. Every model is stopped there, so this
  is unchanged.

Changed rows of the transition table (`—` as in phase 3). Unlisted rows are
unchanged.

| Event \ state | P `Stopped` | `Starting(t)` / `Ready(t)` | P `Stopping(t, then)` | E `Stopping(t)` | P `Copying` |
|---|---|---|---|---|---|
| `OriginRemoved { keep: false }` | as phase 3 | as phase 3 (P: unlink + `Close`; E: `Delete`) | as phase 3 | — | as phase 3 |
| `OriginRemoved { keep: true }` | `origin_group = None` [WriteMeta] | `origin_group = None` [WriteMeta], state unchanged (E stays ephemeral and running) | `origin_group = None` [WriteMeta], `then` unchanged | — | `origin_group = None` [WriteMeta], `then` unchanged |

- A kept ephemeral browser shows under "no group" (grey dot) and ends normally
  when it is closed.
- A persistent one is never deleted by a prune, kept or not.

#### Naming (pure, `src/browsers.rs`)

```rust
pub const RESERVED_NAMES: [&str; 1] = ["list"];        // `kabelsalat browser list`
pub enum NameError { Empty, ControlChar, LeadingDash, Reserved, Taken }
/// Trimmed name if valid and not in `taken` (exact, case-sensitive).
pub fn check_name(name: &str, taken: &[&str]) -> Result<String, NameError>;
/// A group name as a name base: control characters become spaces, trimmed,
/// leading '-' stripped (then trimmed again), "browser" if empty or reserved.
pub fn name_base(group_name: &str) -> String;
/// `base` if free, else `base 2`, `base 3`, … — the first free one.
pub fn auto_name(base: &str, taken: &[&str]) -> String;
pub fn display_name(name: &str, uuid: &str) -> String;
pub fn tab_title(name: &str, uuid: &str, home: bool) -> String;
```

- **Rules.** A name is not empty after trimming and contains no control
  characters (so no tab or newline: it is one field of `browser list`). It
  does not start with `-` (it would parse as a flag), is not `list`, and is
  unique among all browsers with a model. Matching and uniqueness are exact
  and case-sensitive, like group names (`cli::resolve_group`).
- `taken` is every model's name except the browser being renamed.
- **Legacy names are not rewritten.** Browsers from phases 2–3 may have empty,
  duplicate or rule-breaking names. They are shown through `display_name` and
  are always reachable by uuid. Renaming applies the rules.
- **A group rename does not rename browsers.** A browser's name is chosen once
  (from the group name at creation, or by the user) and changes only through
  Rename. This is documented in phase 5.

#### Lifecycle additions (`src/browsers.rs`, inside the fence)

- **`Event::Rename { name: String }`.**
  - In every non-doomed state: `id.name = name` [WriteMeta]. If the name is
    equal, —.
  - In a doomed state: —.
  - The app validates with `check_name` before sending, so `step` does not
    validate.
- **`OriginRemoved { keep: bool }`** as in the table above.
- **`Menu` gains `rename: bool`** (= not doomed). `MenuEntry` gains `Rename`
  (`action()` = `None`, like `Close`; the app opens the rename dialog).
- **`BrowserModel::run_state(&self) -> RunState`**, an exhaustive match, with
  `pub enum RunState { Ready(CdpEndpoint), Coming, Stopped, Going }`:
  - `Ready` = `Ready`;
  - `Coming` = `wants_running` without an endpoint;
  - `Going` = doomed;
  - `Stopped` = everything else (P `Stopped`, `Stopping(Stay)`,
    `Copying(Stay)`).

  It feeds the `+` menu and the CLI snapshot.
- **Coverage test.** `event_index` gains `Rename` and splits `OriginRemoved` by
  `keep`, so `EVENTS` goes from 14 to 16. The expectation function encodes the
  rows above. Added invariants:
  - `Rename` changes only `id.name` and emits only `WriteMeta`;
  - `OriginRemoved { keep: true }` never emits `Stop`, `Spawn` or `RemoveDir`
    and never changes the variant;
  - after any `OriginRemoved`, `origin_group` is `None` or the browser is gone.

#### The `+` menu

- An `adw::TabBar::set_end_action_widget` `gtk::MenuButton` (`list-add-symbolic`,
  tooltip "Browsers").
- Its popover is rebuilt each time it opens from
  `browsers::start_menu(entries, groups)`:

  ```rust
  pub struct StartEntry { pub uuid: String, pub name: String, pub origin: Option<String> }
  pub struct StartSection { pub label: String, pub entries: Vec<StartEntry> }
  /// Stopped persistent browsers in sections by origin group, in sidebar
  /// order, then "No group" (origin None or not a current group). Inside a
  /// section: by name, then uuid. Empty sections omitted.
  pub fn start_menu(entries: Vec<StartEntry>, groups: &[(String, String)]) -> Vec<StartSection>;
  ```

  - The app passes the models whose `run_state()` is `Stopped`.
  - A group's label is its name, or "Unnamed group" if the name is empty.
- **"New browser…"** comes first. An `adw::AlertDialog` with an entry,
  pre-filled with `auto_name(name_base(active group name), taken)` and
  validated live with `check_name` (the error is shown under the entry, and
  "Create" stays disabled while the name is invalid). It sends
  `Msg::NewBrowser { name }`: `BrowserModel::create` with origin = active
  group, ephemeral, behind `spawn_gate`. The page opens interactively:
  selected in the active group, area visible.
- **A stopped entry** is a submenu named after the browser:
  - **Start** sends `Msg::StartBrowser { uuid }`: `Event::Start` behind
    `spawn_gate`. It is selected in the active group, and the area is visible.
  - **Rename…, Save/Update baseline, Reset to baseline…, Delete completely…**
    — the same entries, dialogs, confirmations and messages as the tab menu
    (taken from `BrowserModel::menu`, which already covers `Stopped`; phase 3
    allows these actions on a stopped persistent browser and it stays
    stopped). There is no Close entry.
- Unknown or unreadable metas never appear (they have no model).

#### Tab menu and markers

- **Actions follow the clicked tab.**
  - `connect_setup_menu` records the page's `PaneKind` in
    `PaneHost.menu_target: Rc<RefCell<Option<String>>>`.
  - It enables the actions from that browser's `Menu`, kept in
    `PaneHost.menus: Rc<RefCell<HashMap<String, Menu>>>` and filled by
    `refresh_browser_ui`.
  - Android pages get no actions (as today).
  - The actions send uuid-carrying messages: `BrowserAction { uuid, action }`,
    `RenameBrowserDialog { uuid }`, `CloseBrowser { uuid }`.
- **Entries, in order:** Rename…, Save baseline / Update baseline…, Reset to
  baseline…, Delete completely…, Close browser. Confirmations are as in phase
  3 (`browsers::confirm`).
- **Rename… dialog.** Like "New browser…", pre-filled with the current name.
  It sends `Msg::RenameBrowser { uuid, name }`, which becomes
  `Event::Rename`.
- **Header popover** (`src/app.rs:1431-1492`). The Close, Save, Reset and
  Delete buttons are removed; the actions live in the tab menu.
  - It keeps the CDP endpoint of the active group's *home* and its copy button,
    labelled "This group's browser (KABELSALAT_CDP)".
  - It is visible when the active group has a home.
  - **Start menu (user decision 2026-12-11).** Below the CDP block the popover
    carries the same start menu as the strip's `+` ("New browser…" and the
    stopped browsers by group, each with its submenu), built from the same
    `start_menu` / `submenu_entries` and routed through the same messages. It
    is always reachable, also when the host has no page and the strip is
    hidden; the strip's `+` stays. The popover button is therefore shown for
    every local group, not only one with a home; the CDP block is hidden
    without a home.
  - `active_browser`, `active_browser_offers` and `active_save_entry` are
    removed.
- **Lock.** It moves from `TabPage::set_icon` to `set_indicator_icon`
  (`changes-prevent-symbolic`, `indicator-activatable = false`, tooltip
  "Persistent: logins are kept").
- **Origin dot.** `TabPage::set_icon` with a `gdk::MemoryTexture` (a `GdkTexture`
  is a `GIcon`), a filled circle in the origin group's palette colour.
  - Without an origin, or with an origin that is not a current group, the dot
    is grey `#9a9996`.
  - The pixels come from the pure `state::dot_rgba(rgb: [u8; 3], size: u32) ->
    Vec<u8>`.
  - The colours come from a new `GROUP_PALETTE_RGB: [[u8; 3]; 6]` beside
    `GROUP_PALETTE` (`src/app.rs:41`). A test checks that the CSS in
    `src/lib.rs` gives each `.group-cN` that colour.
- **Screenshot.** `capture_front_pane` captures the page from
  `resolve_selection` for the active group.

#### Android in the shared host

- The Android page is added to the global host like a browser page, so every
  group's strip shows it.
- Ownership is unchanged: `Group.android` (the owner holds the handle and gets
  `KABELSALAT_ANDROID_*`), `android::claim`, `SavedState.android_owner`.
- `Alt-3` in any group behaves as follows:
  - Android running: select it and show the area, with no ownership change
    (the group's agents still do not get the Android env).
  - Android not running: `spawn_android` for this group as today, selected,
    area visible.
  - The "already open in group …" notice now appears only if a claim races.
- **Owner pruned.** `prune_empty_groups` calls `close_android(owner)` before
  dropping the group, so env, page and session are torn down explicitly. Today
  the handle is dropped with the group.

#### Restore

- `SavedState` gains `#[serde(default)] open_browsers: Option<Vec<String>>`:
  the uuids of the browsers that `wants_running` at save, in tab-strip order.
- `SavedGroup.browser_open` keeps its phase-3 meaning (the home wants to run;
  `browser_open_desired`).
- Pure `state::restore_starts(saved: &SavedState, has_model: impl Fn(&str) ->
  bool) -> Vec<RestoreStart>`, with `RestoreStart { Browser(String),
  Home(String /* group uuid */) }`:
  1. `Browser(uuid)` for each uuid in `open_browsers` that has a model, in
     order.
  2. Then `Home(group)` for each group with `browser_open` whose home is
     neither listed in step 1 nor has a model. This includes an ephemeral
     home, which is gone after the exit and gets a new one through
     `home_choice`.
  3. `None` (a pre-phase-4 file) → step 2 only. This is exactly today's rule.
  4. Duplicates are dropped.
- Ephemeral browsers other than homes are not recreated: an ephemeral browser's
  identity ends with it.
- `pending_browser_restore: Vec<usize>` becomes `Vec<PendingStart>`
  (`PendingStart { Home(usize), Browser(String) }`).
  - `queue_browser_spawn` / `cancel_queued_spawn` take a `PendingStart`.
  - The maintenance gate, the order (the page the active group shows
    first, note 35) and the one-per-idle restore are kept.
- At start-up, only the active group's area may be visible: when it was
  visible at the save (`SavedGroup.area_visible`, older files
  `browser_open`) and the page it shows comes back (note 35). A group's saved selection (`SavedGroup.selected`,
  decision 9) is applied at start-up only when its page comes back with the
  restore (`state::restored_selection`); every other selection starts empty
  and resolves to the home.

#### Hidden browsers are not throttled

- **No throttling in this phase.**
  - Unselected pages of the tab view are unmapped (its internal stack maps
    only the visible child), as hidden per-group hosts are today. This pauses
    the pane's pump.
  - Chromium keeps running, and the compositor thread keeps answering frame
    callbacks.
- **The cost model is unchanged.** Today, N groups with browsers run N
  Chromiums; with this design, N running browsers run N.
- Pausing frame callbacks for unmapped panes belongs in klamottenkiste and is a
  follow-up (see review list). The manual check measures the CPU use of a
  hidden page.

### Changes

| Where | Change |
|---|---|
| `src/state.rs` `PaneKind` (`:705-742`) | `Browser(String) \| Android`, `Clone + Hash`; `widget_name() -> String`, `from_widget_name` parses the uuid; `title`, `other` removed |
| `src/state.rs` pane helpers (`:744-823`) | `BrowserKeyFacts` / `BrowserKeyStep` reworked (`HomeFact`; `Hide, Select, Show, Start, Create`); `front_after_open`, `front_after_close` replaced by `selection_after_open`, `selection_after_close`; new `resolve_selection`, `home_groups`, `in_use_elsewhere`, `restore_starts`, `RestoreStart`, `dot_rgba`; `quiet_open_visible` kept |
| `src/state.rs` `SavedState` (`:252`) | `browser_split: Option<f64>`, `open_browsers: Option<Vec<String>>` (both `serde(default)`) |
| `src/browsers.rs` lifecycle | `Event::Rename`, `Event::OriginRemoved { keep }` (`on_origin_removed`, `:1205`), `Menu.rename`, `RunState`, `run_state()`; `event_index`, `EVENTS` (`:3972`, `:4028`) and the expectation function |
| `src/browsers.rs` outside the fence | `MenuEntry::Rename` (`:1639`); `RESERVED_NAMES`, `NameError`, `check_name`, `name_base`, `auto_name`, `display_name`, `tab_title`; `HomeCandidate`, `HomeChoice`, `home_choice`; `StartEntry`, `StartSection`, `start_menu`; `plan_links` (`:461`) loses the duplicate rule |
| `src/app.rs` `Group` (`:420-514`) | `panes`, `front_pane`, `browser_split` removed; `selected: Option<PaneKind>`; `has_panes`, `front_widget`, `add_pane` removed (host-level now) |
| `src/app.rs` `PaneHost` (`:519-710`) | one instance `App.panes`; `new(input)`; kind-by-reference methods, `add(…, position)`; `menu_target`, `menus`; `set_browser_menu` replaced by `set_page_markers(uuid, title, tooltip, dot, lock)`; `+` end action widget |
| `src/app.rs` `App` (`:707-868`) | `panes`, `browser_split`, `restart_slots`; `attached_host: Option<usize>` → `host_attached: bool`; `pending_browser_restore: Vec<PendingStart>`; `GROUP_PALETTE_RGB` |
| `src/app.rs` `Msg` (`:894-1179`) | `CloseBrowser { uuid }`, `BrowserAction { uuid, action }`, `PaneSelected(PaneKind)`; new `NewBrowserDialog`, `NewBrowser { name }`, `StartBrowser { uuid }`, `RenameBrowserDialog { uuid }`, `RenameBrowser { uuid, name }` |
| `sync_pane_host` (`:3877`), `apply_browser_split`, `on_browser_split_changed` (`:4506`), `save_state` (`:3008`), `shutdown` (`:2598`) | global host and split, home marking, `open_browsers` |
| `toggle_browser` (`:3988`), `start_group_browser` (`:4115`) → `start_home(id, interactive)` | key steps above; `home_choice` |
| `exec_spawn` (`:4306`), `remove_browser_page` (`:4087`), `settle_area` (`:4236`), `browser_run` (`:4200`), `refresh_browser_ui` (`:4255`) | page into/out of the global host with restart slots; selection rules for every group; `settled_area` for every group; markers |
| `exec_publish_endpoint`, `exec_unpublish_endpoint` (`:4423`, `:4435`), `browser_group` (`:4292`) | fan-out via `home_groups`; `browser_group` removed |
| `browser_action` (`:4146`), `close_browser` (`:4048`), header popover (`:1431-1492`), `active_browser*` (`:3717-3747`) | uuid from the message; popover reduced to the home's CDP |
| `prune_empty_groups` (`:5829`) | `OriginRemoved { keep }` to every browser of the origin; `close_android` for the owner |
| `restore_or_fresh` (`:2712`), `start_browser_maintenance` (`:4784`), `restore_browser` (`:4848`) | `restore_starts`, `PendingStart`; fresh start sends `keep: false` |
| `toggle_android` (`:5155`), `spawn_android` (`:5107`), `open_android` (`:5178`), `close_android` (`:5218`) | page in the global host; select when running elsewhere |
| `capture_front_pane` (`:3777`), `active_front_running` (`:3759`), `active_panes_hidden` (`:3749`), `focus_panes_or_terminal` (`:3966`) | read `resolve_selection` and the global host |
| `CLAUDE.md` | no-focus invariant (text in phase 5, "Documentation"), landed with this phase because the behaviour changes here |

Order of work:
1. `src/browsers.rs` naming (`check_name`, `name_base`, `auto_name`,
   `display_name`, `tab_title`), `home_choice`, `start_menu`, the `plan_links`
   change.
2. Lifecycle: `Rename`, `OriginRemoved { keep }`, `Menu.rename`, `run_state`.
   Extend the indices first, so the coverage test goes red, then go row by row
   to green.
3. `src/state.rs`: the `PaneKind` rework with its selection, visibility and
   key rules, `home_groups`, `in_use_elsewhere`, `restore_starts`, `dot_rgba`,
   and the `SavedState` fields.
4. `src/app.rs`: global host, `sync_pane_host`, split, and `PaneSelected`
   (does not compile apart from 3).
5. Homes, fan-out, prune.
6. `+` menu, tab menu, dialogs, markers.
7. Restore.
8. Android in the host.
9. CLAUDE.md.

### Tests

`src/browsers.rs`:

- `check_name`: ok and trimmed; empty; whitespace only; tab; newline; leading
  `-`; `list`; taken (exact); taken only case-insensitively → ok.
- `name_base`: empty → `browser`; `-x` → `x`; `--` → `browser`; control
  character → space; `list` → `browser`.
- `auto_name`: free base; `base 2` when the base is taken; skips a taken
  `base 2`.
- `display_name`, `tab_title`: empty name → `browser <uuid8>`; home suffix.
- `home_choice`:
  - adopts a stopped persistent browser of the exact name;
  - adopts a running persistent one;
  - ignores an ephemeral one of that name (→ `base 2`);
  - ignores a doomed one;
  - with no match → `Create(auto_name)`;
  - with two adoptable browsers → the first in input order;
  - for an empty or reserved group name → base `browser`, never adopts
    (also not a persistent `browser`); a group named `browser` adopts it.
- `start_menu`: sections in group order then "No group"; an origin naming a
  pruned group goes to "No group"; sorted by name then uuid; empty sections
  omitted; an unnamed group is labelled.
- `plan_links`: `a_browser_linked_by_two_groups_stays_linked_by_both`; the
  other link tests unchanged.
- Lifecycle:
  - `rename_on_a_ready_browser_writes_the_meta`;
  - `rename_on_a_doomed_browser_is_ignored`;
  - `rename_to_the_same_name_is_ignored`;
  - `origin_removed_kept_leaves_a_ready_ephemeral_browser_running_without_origin`;
  - `origin_removed_kept_leaves_a_save_in_progress_alone`;
  - `origin_removed_not_kept_is_phase_three`;
  - `run_state` and `menu().rename` for every state index;
  - the coverage test with 16 events.
- `MenuEntry::Rename` has no action and is enabled by `menu.rename`.

`src/state.rs`:

- `PaneKind` round trip through `widget_name` for a browser uuid and for
  Android. An unknown name, and `pane-browser:` without a uuid, give `None`.
- `resolve_selection`: selected and open; selected and closed → home; no home
  → first page; empty host → `None`; selection of Android.
- `selection_after_open`: interactive takes the page; quiet keeps; quiet with
  no selection takes the page.
- `selection_after_close`: the selected page is dropped; another page's close
  keeps; `coming_back` keeps.
- `browser_key_step`: every row of the key table, including "visible but
  empty, nothing queued" → not `Hide`.
- `home_groups`: none; one; two groups; another browser ignored.
- `in_use_elsewhere`: home; selection; neither; Android selection ignored.
- `restore_starts`: old file (`None`) = homes only; listed persistent in order;
  listed uuid without model dropped; ephemeral home recreated as `Home`; home
  also listed → no duplicate `Home`.
- `SavedState` round trip with `browser_split` and `open_browsers`; an old
  file loads both as `None`.
- `dot_rgba`: size², the centre is opaque in the given colour, a corner is
  transparent.

`src/app.rs` (pure helpers): `settled_area` with the global `has_panes` (an
existing test, new name); `GROUP_PALETTE_RGB` matches the CSS in `src/lib.rs`;
`the_effect_executor_keeps_the_lifecycle_rules` still passes.

Manual check (GTK):
- Two groups: one strip in both, each keeps its selection across switches, and
  the split is the same in both.
- `Alt-2` selects and marks the home.
- `+` → New browser, and starting a stopped persistent browser of another
  group; Rename, Reset and Delete on a stopped one from its `+` submenu.
- Rename.
- Close A's home from B: A's `tmux show-environment KABELSALAT_CDP` is unset,
  then restored by A's `Alt-2`.
- Prune a group while B shows its ephemeral browser: it stays, with a grey dot.
- A save/reset restart keeps the tab's position and selection.
- Android shows in both groups.
- CPU use of a hidden page compared to a shown one.

## Phase 5 — CLI and docs

### Problem

- `Cli::Browser { group: Option<String> }` (`src/cli.rs:83`) has no name and no
  subcommand. `parse_browser` (`:390`) rejects any positional argument.
- The snapshot (`control::publish`, `src/control.rs:48`) has groups only, and
  each one carries only its home endpoint.
- **Forwarding in `src/lib.rs:104-124`.**
  - The argv is rebuilt only for `Browser { group: Some(_) }`; everything else
    falls through `_ => args`.
  - A `Browser` variant that carries a name would be cut back to `browser -g
    <group>` the moment that arm matches it with `..`, or would keep
    `KABELSALAT_GROUP`-dependent arguments unresolved.
  - The forwarding must be explicit per subcommand.
- **A starting browser.** `dispatch` decides from the snapshot, so it cannot
  wait for a browser that is still starting. Today's answer for the home
  ("bringing up …; read KABELSALAT_CDP …") has no equivalent for a named
  browser, which has no env variable.

### Design

#### Grammar

```
kabelsalat browser [-g|--group <group>]   endpoint of the group's home (unchanged)
kabelsalat browser <name|uuid>            endpoint of a named browser
kabelsalat browser list                   every browser, one per line
```

```rust
pub enum BrowserCmd {
    Home { group: Option<String> },
    Named { selector: String },
    List,
}
// Cli::Browser(BrowserCmd)
```

`parse_browser` reads the arguments as follows:

| Arguments | Result |
|---|---|
| none, or only `-g G` | `Home` |
| `list` with nothing after it | `List` |
| one positional argument not starting with `-` | `Named` |
| `-g` together with a positional (in either order) | usage error "a browser name and --group exclude each other" |
| `list` followed by anything | usage error "browser list takes no arguments" |
| a second positional | `unknown argument` |
| an empty value | `needs a value`, as today |

- Names cannot start with `-` (phase 4 rules), so no `--` is needed.
- Because `list` is reserved, a positional `list` always means the
  subcommand. A legacy browser named `list` is reachable by uuid.
- `with_default_group` fills the group for `Home` only.
- `needs_instance` is true for all three forms.

#### Snapshot

```rust
pub struct BrowserInfo {
    pub uuid: String,
    pub name: String,
    pub origin: Option<String>,          // group uuid
    pub persistent: bool,
    pub run: BrowserRun,
}
pub enum BrowserRun { Ready(String /* endpoint url */), Coming, Stopped, Going }
pub struct Snapshot { pub groups: Vec<GroupInfo>, pub browsers: Vec<BrowserInfo> }
```

- `control::publish(Snapshot)` and `control::snapshot() -> Snapshot` replace
  the group-only forms.
- `publish_groups` becomes `publish_snapshot` and maps each model with
  `run_state()` to a `BrowserRun`.
- The order is the running browsers in tab-strip order, then the stopped ones
  in `start_menu` order.
- Going (doomed) browsers are included, so `<name>` can explain itself.
- `cli::dispatch(cli, snapshot: &Snapshot, caller_cwd)`. Every existing arm
  reads `snapshot.groups`.

#### Resolution

`cli::resolve_browser(browsers, selector) -> Result<&BrowserInfo, ResolveError>`
works exactly like `resolve_group`: an exact uuid first, then an exact,
case-sensitive name. Several matching names give `Ambiguous(uuids)`.

#### Dispatch

| Command | State | stdout | stderr | Exit | Action |
|---|---|---|---|---|---|
| `browser <sel>` | not found | — | no browser matching '\<sel\>'; try "kabelsalat browser list" | 3 | — |
| | ambiguous | — | '\<sel\>' matches N browsers; use one of these uuids instead: + uuids | 3 | — |
| | `Ready(url)` | `url` | — | 0 | — |
| | `Coming` | — | browser '\<name\>' is starting; run "kabelsalat browser \<name\>" again for its endpoint | 0 | — |
| | `Stopped` | — | starting browser '\<name\>'; run "kabelsalat browser \<name\>" again for its endpoint | 0 | `StartBrowser { uuid }` |
| | `Going` | — | browser '\<name\>' is being deleted | 4 | — |
| `browser list` | — | one line per browser | — | 0 | — |
| `browser [-g G]` | as today | | | | |

- **`list` lines** are `format!("{}\t{}\t{}\t{}\t{}\t{}\n", uuid, name, origin,
  run, kind, endpoint)`:
  - `origin` is the origin group's name, or `-` when there is no origin or it
    is not a current group;
  - `run` is `running` for `Ready` and `Coming`, `stopped` otherwise;
  - `kind` is `persistent` or `ephemeral`;
  - `endpoint` is the url, or `-`.

  An empty name prints empty, as `groups` does.
- **Exit 3** now means "no such group or browser". The constant `EXIT_GROUP`
  keeps its name; its doc and the help text say both.
- **Starting browsers.** There is no wait in the CLI. The
  answer is a stderr line, exit 0 and an empty stdout, the same contract as
  `browser -g G` today. Agents poll until stdout is not empty (SKILL.md gives
  the loop). An action is sent only for `Stopped`. Once the start runs the
  browser is `Coming`, so later polls send nothing; while the start waits for
  start-up maintenance the browser stays `Stopped` and every poll sends
  `StartBrowser` again, which `queue_browser_spawn` deduplicates (note 24).
- `Action::StartBrowser { uuid }` → `control::request_start_browser(uuid)` →
  `Msg::OpenNamedBrowser { uuid }`. The app re-checks the model:
  - if it is `Stopped`, it sends `Event::Start` behind `spawn_gate`, queued as
    `PendingStart::Browser`;
  - otherwise it does nothing.

  The start is **quiet**:
  - no focus, no raise, no group switch;
  - no group's `panes_visible` changes;
  - `selection_after_open(…, interactive: false)` for the browser's home
    groups, so only a home group without a selection takes it;
  - the page is seen only where an area is already visible in the active group.
- **`browser [-g G]`.** The contract is unchanged:
  - it prints G's home endpoint, or starts the home (`home_choice` when there
    is none) with the stderr hint and `OpenBrowser`;
  - a remote group still gives exit 3 with the local-only message.

  `open_browser` (`src/app.rs:5047`) calls `start_home(id, interactive: false)`
  and keeps `quiet_open_visible` for G.

#### Forwarding (`src/lib.rs`)

`cli::browser_argv(argv0: &str, cmd: &BrowserCmd) -> Vec<String>` (pure, next
to `android_argv`) rebuilds each of the three forms:

- `Home { group: Some(g) }` → `browser -g g`
- `Named { selector }` → `browser <selector>`
- `List` → `browser list`

`src/lib.rs` uses it for every `Cli::Browser(_)` after `with_default_group`.
`Home { group: None }` cannot get there, because `with_default_group` fails
first.

### Changes

| Where | Change |
|---|---|
| `src/cli.rs` | `BrowserCmd`; `Cli::Browser(BrowserCmd)` (`:83`); `parse_browser` (`:390`); `with_default_group` (`:158`) for `Home`; `BrowserInfo`, `BrowserRun`, `Snapshot`; `resolve_browser`; `dispatch` (`:872`) takes `&Snapshot` and gains `Named` and `List`; `Action::StartBrowser`; `browser_argv`; `resolve_failure` (`:1200`) gains a browser wording; `help_text` (`:305`) lists the three forms and exit 3's new meaning |
| `src/control.rs` | `publish(Snapshot)` (`:48`), `snapshot() -> Snapshot` (`:60`), `request_start_browser`; `handle_command_line` (`:171`) handles `StartBrowser` |
| `src/lib.rs:104-124` | `browser_argv` for every `Cli::Browser` |
| `src/app.rs` | `publish_groups` (`:3101`) → `publish_snapshot`; `Msg::OpenNamedBrowser { uuid }` → `open_named_browser` |
| docs | below |

Order of work: grammar and parse, then `browser_argv` and the `lib.rs` arm,
then the snapshot types with `dispatch` over `Snapshot` (mechanical for the
existing arms), then `resolve_browser`, `Named`, `List`, then `control.rs` and
`app.rs` wiring, then docs.

### Tests

`src/cli.rs`:

- Parse:
  - `browser` → `Home{None}`;
  - `browser -g x` → `Home{x}`;
  - `browser web` → `Named`;
  - `browser list` → `List`;
  - `browser web -g x` and `browser -g x web` → usage error;
  - `browser list x` → usage error;
  - `browser a b` → unknown argument;
  - `browser -x` → unknown argument.
- `with_default_group` fills `Home` only. `Named` and `List` are unchanged
  without `KABELSALAT_GROUP`.
- `browser_argv` round trip: `parse(browser_argv(cmd)) == Cli::Browser(cmd)`
  for each form, including a name with a space.
- `resolve_browser`: uuid beats a name equal to another uuid; exact name;
  case differs → not found; two of the same name → ambiguous with uuids.
- Dispatch `Named`: each row of the dispatch table (stdout, stderr, code,
  action).
- Dispatch `List`: tab-separated lines with all six columns; no origin → `-`;
  origin group gone → `-`; `Coming` → `running` and `-`; `Stopped` →
  `stopped`; an empty name gives an empty column; no browsers → empty output,
  exit 0.
- Existing `browser -g` tests unchanged apart from the `Snapshot` wrapper.
- `help_lists_browser_name_and_list`.

`src/control.rs`: `a_start_browser_request_without_a_gui_is_refused`;
`snapshot_is_empty_before_any_gui_publishes` over `Snapshot`.

### Documentation

- **`CLAUDE.md`** (landing with phase 4 where marked).
  - The no-focus invariant becomes:

    > A CLI-created tab must not steal focus: no activate, no window raise, no
    > active-group change, and no change to a group's selected pane. `kabelsalat
    > browser` and `kabelsalat android` are the two commands that touch the
    > shared pane host. `browser [-g G]` starts G's home browser and shows the
    > area only when G is active and the host was empty; `browser <name>`
    > starts a stopped browser and changes no group's area; neither selects a
    > page in a group that has a selection. `android` forwards control-socket
    > commands to the Android pane of the named group, which must own it.
    > `kabelsalat overview root` and `kabelsalat overview issues` touch no pane
    > and never change a group's overview mode, the active group or focus; the
    > user flips "Terminals | Overview" in the header bar themselves.
  - Architecture: one global `PaneHost`; per group only `selected`,
    `panes_visible` and the home link. Pane selection and visibility rules are
    in `src/state.rs`; naming, home choice and the `+` menu are in
    `src/browsers.rs`.
  - Runtime facts:
    - `SavedState.open_browsers` and `browser_split`;
    - `SavedGroup.browser` is the home browser and may be shared;
    - a group rename does not rename browsers.
- **`skills/kabelsalat/SKILL.md`**, browser section:
  - Browsers are shared and named. `KABELSALAT_CDP` is the group's home
    browser, which may not be the tab the user is looking at (the home tab is
    marked "· home").
  - `kabelsalat browser list` and `kabelsalat browser <name>`, with the poll
    loop: `until ep=$(kabelsalat browser web) && [ -n "$ep" ]; do sleep 0.5;
    done`.
  - Exit 3 also covers an unknown browser.
  - An agent cannot rename, save, reset or delete a browser.
  - Another group's agents may use the same browser at the same time, so
    agents should open their own page rather than drive the user's current
    one.
  - The Android paragraph changes from "next to the group's browser" to "in
    the shared pane strip".
- **`README.md`**: features (shared browsers, `+` menu, tab menu, home marker),
  the command-line block (`browser <name>`, `browser list`), behaviour notes
  (closing stops the browser for every group; a pruned group's ephemeral
  browser stays while another group uses it; a group rename does not rename
  browsers).
- **Notes in older specs** pointing here: `2026-07-24-browser-pane-design.md`
  (ownership and host superseded), `2026-07-30-cdp-endpoint-design.md` (home
  browser, fan-out), `2026-07-26-cli-and-agent-skill-design.md` (`browser`
  grammar), `2026-10-07-android-pane-design.md` (Android page in the shared
  host).
- `2026-12-02-shared-browsers-design.md`: sub-projects 4 and 5 marked
  specified here.

## Carried-over items, resolved

| Item | Where |
|---|---|
| `AdwTabPage:child` construct-only; `PaneKind` and the state helpers | "The global host", "`PaneKind`", "Selection and visibility rules" |
| Reparenting a `WaylandPane` | "The global host": attach/detach in one slot, no reparent |
| Throttling hidden browsers | "Hidden browsers are not throttled" |
| Home tab marking | "Home browsers", marking |
| Env fan-out; stopping A's home from B | "CDP env fan-out", "Stopping another group's home" |
| CLI: starting browser, `lib.rs` forwarding, exact matching, `<name>` with `-g`, name rules, `list` and uuid selector | Phase 5 "Grammar", "Resolution", "Dispatch", "Forwarding"; phase 4 "Naming" |
| `auto_name` and adoption | "Naming", "Home browsers" |
| Ephemeral browser of a pruned origin | "Pruning re-homes instead of killing" |
| Remote groups | "CDP env fan-out" |
| Group rename | "Naming"; documented in phase 5 |
| CLAUDE.md no-focus invariant | Phase 5 "Documentation" (lands with phase 4) |

## Decided by the spec author (review)

1. **"In use" for a pruned origin** means "home or selection of a remaining
   group". An ephemeral browser that no one uses dies with its origin, as in
   phase 3. A running persistent browser no one uses is stopped (kept).
2. **Shared homes are allowed** via name adoption. `plan_links` no longer
   de-duplicates, and `SavedGroup.browser` is not unique.
3. **Adoption takes persistent browsers only** (running or stopped, not doomed),
   matching the group's name base exactly. Ephemeral browsers are never
   adopted.
4. **Neither `+` nor "New browser…" changes a home.** There is no "make this
   the group's browser" action. The home changes only when it is gone or
   through adoption at creation. A tab-menu entry for it is a possible
   follow-up.
5. **No confirmation when closing another group's home.**
6. **Name rules.** Uniqueness and matching are exact and case-sensitive. `list`
   is reserved. Legacy names are never rewritten automatically.
7. **Home marker.** The title suffix is " · home" (active group only), plus a
   tooltip. The lock moves to the tab's indicator, and the origin dot is the
   tab icon (grey for no group).
8. **The header popover loses the lifecycle actions.** It keeps only the home
   CDP endpoint and its copy button, plus the start menu (user decision
   2026-12-11: the strip's `+` is unreachable while no page is shown). The actions live in the tab menu for a
   running browser and in the `+` menu's per-browser submenu for a stopped
   persistent one (amended 2026-12-11 by the coordinating session: no
   start-before-delete detour).
9. **Selection survives a restart when its page does.** (Amended 2026-12-22,
   from "runtime only", when main's 0.9.0 promise that the front pane
   survives a restart was merged in.) It is saved as `SavedGroup.selected`
   and applied at start-up only when that page comes back with the restore;
   otherwise, and for a file without it, restarts resolve it to the home.
10. **Restore** starts the persistent browsers that ran at exit (in tab order)
    and the homes of groups whose home ran. Non-home ephemeral browsers are not
    recreated.
11. **Alt-2 always selects the home** when showing the area, even when another
    tab was selected before.
12. **Android:** ownership is unchanged. `Alt-3` in a non-owner group selects
    the running Android page without taking ownership. Pruning the owner stops
    Android.
13. **No throttling of hidden browsers** in this work. A klamottenkiste
    follow-up could withhold frame callbacks for unmapped panes.
14. **CLI for a starting browser.** There is no wait: the command prints a
    stderr hint, exits 0 with an empty stdout, and agents poll (same contract
    as `browser -g`). Unknown browser → exit 3 (shared with "unknown group");
    doomed browser → exit 4.
15. **`browser list` columns.** A starting browser counts as `running` with
    endpoint `-`. A doomed browser is listed with `run = stopped`, so `list`
    and `<name>` agree on which browsers exist.

## Implementation notes (2026-12-11)

What the implementation settled, where it differs from or adds to the text
above. Line references above are to `fb1b172` and are stale; find the code
by name.

### Phase 4

1. **Quiet opens select only in home groups.** `selection_after_open` is
   applied quietly (`open_selections`) to the opened browser's home groups,
   for Android to its owner; every other group keeps its selection, also
   `None`. An interactive open (`+` Start, "New browser…", Alt-2, Alt-3)
   sets the acting group's selection directly (`show_in_active`,
   `start_home(id, true)`), so the app never calls
   `selection_after_open(…, true)`. The spec text was amended for this
   (`aadd371`).
2. **Start menu in the header popover too (user decision).** The popover is
   a `gtk::PopoverMenu` rebuilt on every opening (`set_create_popup_func`):
   the CDP row of the home ("This group's browser (KABELSALAT_CDP)", a
   custom child) when the group has a home, then the same start menu as the
   strip's `+`, built by one `append_start_menu` with the same actions
   (`PaneHost.start_actions`), messages and gating. The button shows for
   every local group and for a remote group with a home
   (`header_browser_parts(local, linked) = (local || linked, linked)`); a
   remote group without a home has none. The strip's `+` stays.
3. **Links.** `plan_links` and `effective_links` both keep duplicate links
   (one helper, `kept_links`), so the migration does not see a shared home's
   second group as unlinked.
4. **Naming.** `tab_title(name, uuid, home)` takes the uuid for the empty
   name fallback. `display_name` treats a blank (whitespace-only) name as
   empty. `check_name` trims first, so leading or trailing control
   characters such as `"web\n"` give `web`; inside the name they are
   rejected. `NameError::message()` gives the text under the entry.
   `Event::Rename` is not held back by start-up maintenance (`Menu::gated`
   leaves `rename` alone).
5. **Lifecycle.** `OriginRemoved { keep: true }` on an ephemeral `Stopping`
   is `—`, so the "after any `OriginRemoved`" invariant reads "origin
   `None`, or gone or doomed". `MenuEntry::Rename` is first in
   `MenuEntry::ALL`. `run_state()` is built from the exhaustive `doomed`,
   `endpoint` and `wants_running` matches.
6. **Key facts.** `PageFacts` stays (restore, CLI, settle) and gains
   `home() -> HomeFact`; `BrowserKeyFacts::new(page, panes_visible,
   has_panes)` fills `home` from it.
7. **Restore.** `restore_starts` with `open_browsers: None` (a pre-phase-4
   file) gives `Home` for every `browser_open` group, which is the old rule;
   with `Some` only for a home that is not listed and has no model. A
   `Home` whose home has a model and is already started by an earlier
   `Home` is dropped, so a shared home starts once. `PendingStart` lives in
   `src/state.rs`. The active group's starts are sorted first (stable), so
   its pages may come before others in the restored strip. A listed
   browser whose origin group is pruned at start-up is still started and
   shows a grey dot.
8. **`open_browsers`** is built by `state::open_browsers`: the strip's
   browser pages in order, a restarting browser at its restart slot, minus
   those that no longer want to run, then the browsers of queued starts (a
   `Browser` start's uuid, a `Home` start's home if it has one). A save
   inside the restore window therefore loses nothing.
9. **Queued starts.** `start_serves(start, start_home, id, home, selected)`
   takes the home of the group a `Home` start is for, because the dedupe in
   7 leaves one `Home` for a shared home. `QueuedStart` gains `Menu` (a
   queued `+` Start plans like Alt-2). `cancel_queued_spawn` became
   `cancel_queued_spawns(pending, predicate)`; Alt-2 `Hide` cancels every
   start that serves the group (home and selection), also one another
   group waits for; its `queued` fact counts the same starts (amended
   2026-12-22: it counted the home's only). Prune cancels the pruned
   groups' `Home` starts, a queued `New` of a pruned origin that no
   remaining group selected (`cancelled_by_prune`, amended 2026-12-22) and
   a pending Android restore of a pruned group. `restore_browser` first
   checks `take_queued_spawn`, so a start cancelled after its idle message
   was scheduled does not run. `browser_open_desired(linked, queued)`.
10. **Before start-up maintenance** "New browser…" and Start are insensitive
    in both menus (`PaneHost.spawn_actions`). A `+` Start that arrives
    anyway is queued as `PendingStart::Browser`; a "New browser…" that
    arrives anyway is queued as `PendingStart::New { uuid, name, origin }`
    (amended 2026-12-22, see note 34; it used to be dropped with a toast).
    Without an active group both do nothing.
11. **Restart slots** are also given up when a restart fails and the model
    settles `Stopped` without a page: `state::restart_given_up(wants_running,
    page_open)` drops the slot and the selections kept for the restart.
12. **Area.** `settle_area` became `settle_areas`, run for every group; its
    `wants_running` is the pure `area_wants_running` (home or selected
    browser). A group with neither whose only visible page is another
    group's browser in a save/reset restart has its area hidden while the
    page is away. The header's hidden-panes indicator follows the global
    host, so it also shows in a group that never opened a browser.
13. **Prune.** `state::origin_removals(pruned, origins, remaining)` sends
    `OriginRemoved { keep }` only to browsers whose origin is a pruned
    group. A pruned group's adopted home with another origin is not told
    and keeps running. `close_android` for a pruned owner landed with the
    global host (task 4).
14. **Homes.** `start_group_browser` became `start_home(id, interactive)`
    and `create_home(id, name, interactive)`; `home_choice` gets its
    candidates from `browsers::home_candidates` (every model, by uuid). A
    queued Alt-2 start later runs as `start_home(id, false)`. A new
    browser's default URL is that of the first home group that has one,
    else its origin group's.
15. **Markers.** The tab menu's target is held by the menu closures, not as
    a `PaneHost.menu_target` field. `set_page_markers` sets the title, the
    tooltip (`tab_tooltip(home, remote)`), the origin dot (`origin_rgb`,
    `NO_GROUP_RGB`, a 32 px straight-RGBA `MemoryTexture` from `dot_rgba`,
    which anti-aliases the edge) and the lock indicator. The app CSS moved
    into `pub(crate) const APP_CSS` in `src/lib.rs` so
    `group_palette_rgb_matches_the_css` can read it. A group rename (GUI or
    CLI) calls `mark_pages`, so the start menus' section labels follow.
16. **Dialogs.** `name_dialog` checks the pre-filled name once on opening,
    so a legacy name that breaks the rules shows its problem at once; the
    handlers check again on confirm and show a toast on failure.
17. **Android.** `android::key_step(owner, requester) -> KeyStep { Select,
    Spawn }` decides Alt-3; the "already open in group …" notice remains
    only for a racing claim or a remote group. A quiet Android open (CLI,
    restore) selects it in the owner group if that group had no selection.
18. **Removed:** `browsers::save_entry` (with its test),
    `Msg::CloseHomeBrowser`, `close_browser(id)`, `active_browser*`, the
    transitional `PaneSlot`, `front_after_open` / `front_after_close`.
19. **New pure helpers:** `state::saved_split`, `origin_removals`,
    `restart_given_up`, `PendingStart`, `start_serves`, `open_browsers`;
    `browsers::home_candidates`, `taken_names`, `start_entries`,
    `submenu_entries`, `NameError::message`; `android::KeyStep`,
    `key_step`; in `src/app.rs` `area_wants_running`,
    `page_insert_position`, `take_queued_spawn`, `cancel_queued_spawns`,
    `header_browser_parts`, `browser_menu_msg` (the one match from a menu
    entry to its message), `tab_tooltip`, `origin_rgb`, `GROUP_PALETTE_RGB`.
    `PaneHost` also has `kind_of(widget)` and `kinds()`, and `remove`
    returns the page's strip position.

### Phase 5

20. **Hint wording.** The `Coming` and `Stopped` hints carry the
    `kabelsalat: ` prefix of the `browser -g` hint: `kabelsalat: browser
    '<name>' is starting; run "kabelsalat browser <sel>" again for its
    endpoint` and `kabelsalat: starting browser '<name>'; …`. The quoted
    name is `display_name` (so `browser 1234abcd` for an empty name); the
    command repeats the selector the caller typed, which always resolves,
    shell-quoted where needed (30). The failures (not found, ambiguous, being deleted) have no prefix, like
    the group failures. `resolve_failure` delegates to
    `unmatched(selector, err, what, list_hint)`.
21. **Parsing.** `browser list -g x` gives the `--group` clash, not "browser
    list takes no arguments". An empty positional (`browser ""`) is
    `unknown argument ''`, as is any positional starting with `-`.
22. **`list` origin column.** `-` when there is no origin or the group is
    gone; the group's uuid when it exists but has no name (the module's
    `display_name(group)`). An empty browser name still prints an empty
    column.
23. **Snapshot order** (`browsers::cli_browsers(models, strip, groups)`,
    pure): the strip's browsers in strip order (a stopped browser still in
    the strip, persistent stopping to stay, listed once there), then the
    other stopped ones in `start_menu` order, then the rest (starting or
    doomed outside the strip) by name, then uuid. `App::strip_browsers` is
    shared with `open_browsers`. Every browser change republishes the
    snapshot through `browser_run` → `refresh_browser_ui` →
    `publish_snapshot`.
24. **`browser <name>` during start-up maintenance.** `open_named_browser`
    queues `PendingStart::Browser` with `QueuedStart::Cli` (kept if a `Key`
    or `Menu` origin was queued first). The model stays `Stopped` until the
    start runs, so `browser list` shows it `stopped` and every poll gets the
    `Stopped` answer and sends `StartBrowser` again. That contradicts
    "repeated polls never send a second start" above, but is harmless:
    `queue_browser_spawn` deduplicates, and `open_named_browser` acts only
    on a `Stopped` model.
25. **No GUI.** A `StartBrowser` action without a window prints
    "kabelsalat: no window to start a browser in" and exits 1
    (`EXIT_NOT_RUNNING`), like the other request arms.
26. **Exit codes.** `EXIT_GROUP` (3) is documented as "group or browser not
    found or ambiguous"; `EXIT_FAILED` (4) also covers "browser being
    deleted".
27. **Docs.** The SKILL's poll loop is bounded and stops on a non-zero exit
    (`for i in $(seq 20); do ep=$(kabelsalat browser web) || break; …`)
    instead of the open-ended `until` loop above, which would spin forever
    on exit 3 or 4. `CLAUDE.md` names `src/cli.rs`'s browser resolution and
    the snapshot of groups and browsers in `src/control.rs`.

### Final review

28. **Unnamed groups never adopt.** `home_choice` adopts only
    when the group has a real name: where `name_base` falls back to
    `browser` (empty, blank, dashes only, reserved), it always creates a new
    ephemeral browser named `auto_name("browser", …)`. Before, every new
    (empty-named) group adopted the same persistent `browser` and its
    saved logins. `name_base` is unchanged; the private `given_name_base`
    is it without the fallback.
29. **The start-up prune no longer hides the restored area.** The prune runs
    before the restore queue is filled, so the `OriginRemoved` it sends
    settles every area (`settle_areas`) while nothing is queued and hides a
    restored, still-empty one. `start_browser_maintenance` therefore sets
    every area's visibility itself: visible exactly for the active group
    when it was saved visible and the page it shows comes back (note 35;
    first written as "saved `browser_open` and a start for its home is
    queued"), hidden for every other group. The saved open groups are passed in; a group
    saved closed stays hidden even when a listed browser serves it.
30. **The poll hint quotes its selector.** `cli::shell_quote` leaves a
    selector of ASCII letters, digits and `-_./:,+@%=` alone and puts
    anything else in single quotes, each `'` written `'\''`, so the hint's
    command runs as shown: `kabelsalat browser "web 2"` hints `run
    "kabelsalat browser 'web 2'" again for its endpoint`.

## Implementation notes (2026-12-22)

Merge of `main` (0.9.0: restart in place, `kabelsalat restart`, the sidebar
width and the front pane kept in `state.json`).

31. **The selection is persisted (decision 9 amended).** main kept each
    group's front pane (`SavedGroup::android_front`) across every start;
    under the shared host that is the group's selection. `SavedGroup` gains
    `selected: Option<PaneKind>` (serde: `"android"` or
    `{"browser": "<uuid>"}`), written from `Group.selected`.
    `android_front` is still read (`true` = Android selected, through
    `SavedGroup::saved_selection`) and never written
    (`skip_serializing`); a file with neither field loads with no
    selection, as before.
32. **A saved selection applies only when its page comes back.**
    `state::restored_selection` keeps it when the restore starts that
    browser — listed in `RestoreStart::Browser`, or the home (with a model)
    of a `RestoreStart::Home` group — or, for Android, when
    `android_restore_target` names this group; otherwise the group starts
    with `None` and resolves to the home as before. `restore_or_fresh`
    sets it after the start-up prune and after `restore_starts` decided
    what starts, so it starts nothing and changes no prune decision, the
    active group or focus. Until the page arrives, `resolve_selection` shows
    the home (or first page); quiet opens keep the selection
    (`selection_after_open`), so the page is shown when it comes. A browser
    whose start fails drops the selection through `restart_given_up`, as
    for a save's restart. main's `front_after_open(…, wanted)`,
    `android_front_to_save` and `front_wanted` are not carried over: the
    pending selection itself plays their part.
33. **An exit-time "Delete completely" removes the owed old directory.**
    `exit_browsers` hands `browser::remove_all_at_exit` one
    `browser::ExitRemoval { dir, owed_old }` per browser to remove, the
    owed old directory computed with `browsers::owed_old_dir` before
    anything moves (`App::owed_old`, shared with `exec_remove_dir`). As for
    `RemoveDir`, the old directory goes only after its browser directory
    was moved aside or was not there; one that cannot be moved keeps it.
34. **"New browser…" before start-up maintenance is queued.**
    `PendingStart::New { uuid, name, origin }` carries the uuid chosen at
    once, so the asking group selects it and its area shows it as coming
    (`start_serves`: a new browser serves only the groups that selected
    it). Its name is taken while it waits (`state::queued_names`, in
    `App::taken_names`, and as `reserved` in `browsers::home_choice`, so a
    start-up home created meanwhile gets the next free name) and checked
    again when its turn comes; a clash (left only for a browser renamed to
    it meanwhile, which the rename dialog refuses) drops it with the name
    error as a toast and drops its selection. It is never in
    `open_browsers` (no meta; a restore does not recreate a non-home
    ephemeral browser). It runs with the `+` menu's plan
    (`QueuedStart::Menu`). Its origin is its group while that group still
    exists. When that group is removed while it waits, it is cancelled
    unless a remaining group has selected it (`state::cancelled_by_prune`,
    the rule `origin_removals` applies to a browser with a model); one kept
    that way is created without an origin. The menus stay insensitive
    before maintenance, as for Start.
35. **The active group's area comes back as it was shown.**
    `SavedGroup.area_visible` (`Option<bool>`, `serde(default)`) records
    whether the area was visible at the save, whichever page it showed;
    `browser_open` keeps saying whether the home should run. A file
    without it reads `browser_open` instead (`area_was_visible`), so older
    files restore as before. `state::restore_for_active` orders the
    restore queue so the start that brings up the page the active group
    shows (its restored selection, else its home) runs first, then its
    home's, then the rest; and shows the active group's area when it was
    visible and that page comes back (a start serves it, or its Android
    comes back while Android is selected). It only reorders: what starts
    is still `restore_starts`'s, and every other group comes back hidden.
    This amends note 29 and the restore section, which keyed both on the
    home alone, so a group that showed Android or another browser with
    its home stopped came back hidden.
