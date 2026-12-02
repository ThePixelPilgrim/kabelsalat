# Shared, named browsers with persistent logins

Decouple browsers from groups. A browser becomes a global, named Chromium
instance with its own profile and an origin group. Every group shows every
running browser as a tab and remembers which one it has selected; every group's
agents can use every browser. A browser is ephemeral by default and becomes
persistent when the user saves a baseline after logging in.

Supersedes the ownership and lifecycle parts of
`2026-07-24-browser-pane-design.md` ("each tab group can have at most one
browser", profile keyed by group uuid, `Close browser` deletes the profile).

## Goals

- Several Chromium instances with different logins run in parallel.
- A browser is not tied 1:1 to a group. The browser area of every group shows
  a tab strip with all running browsers; switching groups switches to that
  group's selected tab.
- Logins can be kept: a browser is ephemeral (fresh profile every start) until
  the user explicitly saves a **baseline** of its profile. From then on it is
  persistent, its profile survives stops and app restarts, and it can be
  **reset to the baseline** or **deleted completely** as two separate actions.
- Agents of any group reach any browser by name through the CLI.

## Non-goals

- Importing cookies from the user's everyday Chrome. Its `Cookies` database is
  encrypted with a different keyring key ("Chrome Safe Storage") and does not
  decrypt in our Chromium.
- Exporting or importing Playwright `storageState` / cookie JSON. Possible later
  via CDP `Storage.setCookies`; out of scope here.
- Showing Chromium's own page tabs in kabelsalat. A kabelsalat tab is one
  Chromium instance; its page tabs stay inside Chromium.
- Saving, resetting or deleting a baseline from the CLI. Pinning or destroying
  logins stays a user decision.

## Model

### Browser

```rust
pub struct SavedBrowser {
    pub uuid: Uuid,                 // stable id, names the profile directory
    pub name: String,               // globally unique, user-visible
    pub origin_group: Option<Uuid>, // group it was created in; None = "no group"
    pub persistent: bool,           // true once a baseline has been saved
    pub running: bool,              // restart on next app start (persistent only)
}
```

- `SavedState` gains `browsers: Vec<SavedBrowser>` (`#[serde(default)]`).
- Only persistent browsers are written to `state.json`. Ephemeral browsers live
  in memory only and do not survive an app exit.
- Names are unique across all browsers, compared case-insensitively after
  trimming. An empty name is invalid.

### Group

`SavedGroup` gains:

- `home_browser: Option<Uuid>`: the browser `Alt-2` opens for this group and
  whose endpoint is the group's `KABELSALAT_CDP`.
- `selected_browser: Option<Uuid>`: the tab this group shows.

`browser_open` (browser area visible) and `browser_split` keep their meaning.

### Disk layout

```
<state_dir>/browsers/<browser-uuid>/profile    Chromium --user-data-dir
<state_dir>/browsers/<browser-uuid>/baseline   saved baseline (persistent only)
```

`profile_dir()` takes the browser uuid instead of the group uuid. Seeding
(`seed_profile`) and the `default_url` still apply only to a freshly created
`profile`; the URL is the origin group's `default_url`.

### One process per browser

Each browser has exactly one Chromium process and one `WaylandPane`. Groups only
*display* it, so Chromium's `SingletonLock` (one process per `--user-data-dir`)
never conflicts. Only one group is visible at a time; on a group switch the
selected browser's `WaylandPane` is reparented into the visible browser area.

## Lifecycle

| Event | Ephemeral browser | Persistent browser |
|---|---|---|
| Tab closed / stopped | process stopped, `profile` deleted, entry removed | process stopped, `profile` kept, appears in the `+` menu |
| App exit | process stopped, `profile` deleted | process stopped, `running` recorded |
| App start | — (gone) | restarted if `running`, with its continuing `profile` (`--restore-last-session`) |
| Origin group removed | stopped and deleted | kept, shown under "no group" (`origin_group = None`) |
| Chromium dies (`BrowserDied`) | tab disappears, treated as stopped: `profile` deleted, entry removed | tab disappears, `profile` kept, `running = false`, appears in the `+` menu |
| *Save baseline* | becomes persistent | baseline replaced |
| *Reset to baseline* | n/a | `profile` replaced by a copy of `baseline`, restarted |
| *Delete completely* | same as stop | stopped, `profile` + `baseline` + entry removed |

A persistent browser always restarts from its continuing profile (history, open
pages, cookies refreshed since the baseline). Only *Reset to baseline* goes back.

On app start, a group with `browser_open` whose home browser is gone (ephemeral,
or deleted) gets a new ephemeral home browser named after the group, started
fresh with the group's `default_url`.

### Startup sweep

Replaces the uuid-of-live-group rule. Every entry under `browsers/` that is not
the uuid of a persistent browser in `state.json` is removed (via the existing
`.trash-…` rename and worker-thread delete). Ephemeral profiles left by a crash
are thereby cleaned up.

### Clean stop

Stopping replaces SIGTERM + 300 ms (`TERM_GRACE`) with: CDP `Browser.close`,
wait up to 3 s for the process group to exit, then SIGTERM, then SIGKILL as
today. Without a CDP endpoint (not yet ready), start at SIGTERM.

### Save baseline / reset

Both need a cleanly stopped Chromium, because the profile's SQLite files are
inconsistent while it runs.

Save baseline:

1. Stop cleanly. If the process does not exit within the timeout, abort, keep
   the old state, restart nothing, show a toast.
2. Copy `profile` → `baseline.tmp`.
3. Rename `baseline` away (if any), rename `baseline.tmp` → `baseline`, delete
   the old one.
4. Mark persistent, write `state.json`.
5. Restart Chromium with `--restore-last-session` (open pages come back).

If the copy fails (disk full), `baseline.tmp` is removed, the old baseline (if
any) stays, Chromium is restarted anyway, a toast reports the failure.

Reset to baseline: same steps with `baseline` → `profile.tmp` → `profile`.

Copying the directory keeps cookies encrypted by Chromium; the copy decrypts
because the binary and the keyring key are the same. It also keeps IndexedDB,
localStorage and service workers, which many SSO logins depend on.

## User interface

### Tab strip

The browser area of every group has the same tab strip: one tab per running
browser. A tab shows the name, a dot in the origin group's palette colour (none
for "no group") and a lock icon when persistent.

- Each group remembers its selected tab. On a group switch the area shows it;
  if it is no longer running, it falls back to the group's home browser, then to
  the first tab. With no running browser, an empty state offers "Start browser".
- Closing a tab stops the browser (see lifecycle). No confirmation, as today.

### `+` menu

- "New browser…": asks for a name, origin = current group, starts ephemeral.
- Stopped persistent browsers, sorted by origin group, then "No group"; click
  starts it and selects it in the current group.

### Tab menu (right click / ⋮)

- Rename…
- Save baseline (label "Update baseline" when one exists)
- Reset to baseline… (persistent only, confirmation)
- Delete completely… (confirmation)

### `Alt-2` / "Browser" menu item

Toggles the browser area as today. When showing it, selects the group's home
browser: creates an ephemeral one named after the group if there is none,
starts it if it is a stopped persistent browser.

### Remote groups

They see the tab strip and can display any browser. They get no home browser
and no `KABELSALAT_CDP` (the endpoint is loopback-only), as today.

## CLI

All under the existing no-focus rules: no activate, no window raise, no
active-group change; a browser started from the CLI comes up hidden unless the
active group displays it.

- `kabelsalat browser [-g G]`: unchanged contract, endpoint of the group's home
  browser, created / started if needed.
- `kabelsalat browser <name>`: endpoint of the named browser, started hidden if
  it is a stopped persistent one. Unknown name: message on stderr, non-zero exit.
- `kabelsalat browser list`: one line per browser — name, origin group name (or
  `-`), `running`/`stopped`, `persistent`/`ephemeral`, endpoint or `-`.

`<name>` is resolved case-insensitively like group names. `list` is a reserved
word and cannot be a browser name.

## Agent environment

`KABELSALAT_CDP` and `PLAYWRIGHT_MCP_CDP_ENDPOINT` of a group's tmux sessions
point to its home browser, written on `CdpReady` as today. Other browsers are
reached with `kabelsalat browser <name>`.

## Migration

On the first start with this version, for each group with a profile at
`browsers/<group-uuid>` (the old layout, detected by a `Default/` subdirectory
directly in it):

1. Restructure to `browsers/<group-uuid>/profile` (rename to a temp name, create
   the directory, rename into `profile`).
2. Copy `profile` → `baseline`.
3. Add a persistent `SavedBrowser` with `uuid = group uuid`, `name = group
   name` (suffix ` 2`, ` 3`, … on collision), `origin_group = group`,
   `running = browser_open`; set it as the group's `home_browser` and
   `selected_browser`.

Migrated profiles become persistent because today they already survive
restarts; migrating them as ephemeral would drop their logins on the next stop.
Migration runs before the startup sweep and before any browser is spawned.

## Code structure

- New pure module `src/browsers.rs` (no GTK, no processes):
  - registry: add / rename / remove, name validation and uniqueness, name
    resolution;
  - selection: which browser a group shows after a switch, home-browser
    fallback;
  - disposition planning: what happens to a browser on stop, app exit, origin
    group removal, delete;
  - sweep planning: which `browsers/` entries to remove, given the persistent
    set and a directory listing;
  - migration planning from groups + directory listing;
  - baseline save / reset as file operations on a directory a test supplies.
- `src/browser.rs`: process and pane per browser, keyed by browser uuid; clean
  stop via CDP.
- `src/state.rs`: `SavedBrowser`, new `SavedGroup` fields.
- `src/cli.rs`: `browser <name>`, `browser list` parsing and output.
- `src/control.rs`: snapshot gains the browser list; new actions for named
  start.
- `src/app.rs`: wiring only — tab strip, `+` menu, tab menu, reparenting,
  dialogs, toasts.

## Testing

Red-green TDD, unit tests at the end of each module:

- `browsers.rs`: name rules, resolution, selection fallback, dispositions per
  event and kind, sweep plan, migration plan (including name collisions and
  groups without a profile), baseline save / reset on a temp dir including the
  failure path (old baseline survives a failed copy).
- `state.rs`: round trip of `SavedBrowser`, old `state.json` without the new
  fields still loads, ephemeral browsers are not serialized.
- `cli.rs`: parsing of `browser`, `browser <name>`, `browser list`, unknown name
  exit code, `list` output format.

`app.rs` wiring and `canvas.rs` stay untested as today.

## Documentation

- `skills/kabelsalat/SKILL.md`, browser section:
  - browsers are global and named; `kabelsalat browser list`,
    `kabelsalat browser <name>`; `KABELSALAT_CDP` = the group's home browser;
  - ephemeral vs persistent: an agent cannot save a baseline. When a workflow
    needs a lasting login, the agent asks the user to log in in the browser
    pane and choose "Save baseline";
  - an agent must not assume an ephemeral browser keeps anything across a stop;
  - security: a persistent, logged-in profile is reachable by any local process
    through the unauthenticated CDP endpoint; treat it as the user's logged-in
    browser.
- `README.md`: browser section (tabs, `+` menu, baseline actions; `Close
  browser` no longer deletes a persistent profile).
- Note in `2026-07-24-browser-pane-design.md` pointing here.

## Security

- Profiles and baselines are plain directories under `~/.local/state`
  (Chromium creates them mode 0700). Baselines contain session tokens in
  Chromium's encrypted form; they are never written to `state.json` or a
  repository.
- The CDP endpoint stays unauthenticated on loopback. Persistence lengthens the
  time a logged-in profile is exposed to local processes; this is documented,
  not mitigated, here.
