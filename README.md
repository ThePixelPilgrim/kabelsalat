# kabelsalat

[![CI](https://github.com/ThePixelPilgrim/kabelsalat/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/ThePixelPilgrim/kabelsalat/actions/workflows/ci.yml?query=branch%3Amain)

A crash-safe GTK4/libadwaita terminal emulator with tabs organised into
colour-coded groups.

- **Shells survive everything.** Tabs are backed by an invisible tmux
  server; crash, quit or upgrade the GUI and every shell reattaches, layout
  intact. With systemd lingering they survive logout too.
- **Claude Code and Codex sessions are resumed.** A tab in which `claude` or
  `codex` runs records its session id; after a reboot the tab comes back as
  `claude --resume` / `codex resume` in the same directory rather than as a
  plain shell.
  This applies to local and remote tabs.
- **Failure is survivable.** Crashed shells keep their output and restart in
  one click; orphaned sessions land in a "Recovered" group. Works without
  tmux, minus the survival guarantees.
- **Groups can live on another machine.** A remote group's tabs are tmux
  sessions on that host, reached over one shared ssh connection — they
  survive the GUI, the network dropping and the next login just like local
  ones.
- **Tabs live in groups.** Colour-coded, nameable, drag-and-drop; the
  sidebar collapses to a compact tab bar.
- **Named browsers, shared by every group.** Each browser is a Chromium with
  its own profile, shown as a tab in one pane strip that every group sees;
  each group remembers which tab it shows. `Alt+2` opens the group's own
  *home* browser, the strip's `+` menu creates more or starts a stopped one.
  A profile is throwaway until you save a baseline (see "Shared browsers"
  and "Persistent browser profiles").
- **Your AI agent sees the web page you see.** A group's home browser hands
  its CDP endpoint to the group's terminals automatically — an agent running
  there inspects and drives the page in front of you, zero configuration;
  any other browser is reachable by name. One camera-button click hands it a screenshot of the pane
  instead, pasted straight into the tab you took it from.
- **A map of the work.** A group can show an overview in place of its
  terminals: a zoomable map of projects, decisions and themes read from
  Markdown files in the repository, with each tab drawn on the node it is
  working on and gaps in the data flagged for an agent to fix.
- **Agent-friendly CLI.** `kabelsalat run -g web -- npm run dev` opens a
  command in a visible tab without stealing focus; a Claude Code plugin
  teaches agents the whole interface.

Written in Rust using [relm4](https://relm4.org/), [libadwaita] and
[VTE](https://gitlab.gnome.org/GNOME/vte).

## Crash-safe sessions

- The layout (groups, tabs, order, active tab) is persisted on every change
  to `$XDG_STATE_HOME/kabelsalat/state.json`.
- Each tab's shell runs in a tmux session on a kabelsalat-owned server
  (private socket, no status bar, no prefix key — tmux is invisible
  plumbing, not a UI). Killing the app never kills the shells; only closing
  a tab does.
- A shell exiting non-zero keeps its final output visible, marks the tab
  with the exit code, and offers a one-click restart — this survives a GUI
  restart too.
- Sessions found without a matching saved tab are adopted into a
  "Recovered" group rather than lost.
- A tab in which Claude Code is running is recreated as
  `claude --resume <id>` when its tmux session did not survive; see
  "Claude Code sessions" below.
- **Resume at boot** (opt-in, from the primary menu): a systemd user unit
  recreates those Claude Code sessions right after boot, before login; see
  "Resume agent sessions at boot" below.
- **Logout survival**: the tmux server is detached from the login session
  (`systemd-run --user --scope`). If lingering is disabled for your user, a
  header-bar icon explains what `loginctl enable-linger` adds and its
  trade-offs, and can enable it for you; the hint can be dismissed
  permanently. The primary menu's *Keep shells running after logout…* entry
  shows whether lingering is on or off, opens the same offer while it is
  off, and turns it off again once it is on.
- **Without tmux** (or tmux < 3.2) everything still works — plain shells,
  no session survival — and a warning icon explains what installing tmux
  enables.

## Keyboard shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+Shift+T` | New tab in the active group |
| `Ctrl+Shift+C` | Copy the selection — or, with nothing selected, open a `claude` tab |
| `Ctrl+Shift+V` | Paste the clipboard |
| `Ctrl+Shift+N` | New group |
| `Ctrl+Shift+H` | New remote group |
| `Ctrl+Shift+W` | Close the active tab |
| `Ctrl+Shift+M` | Move the tab to another group |
| `Ctrl+Shift+G` | Jump to a group |
| `Ctrl+Shift+R` | Group settings (name, browser default URL) |
| `Ctrl+Page Down` / `Ctrl+Page Up` | Next / previous tab |
| `Alt+Page Down` / `Alt+Page Up` | Next / previous group |
| `Alt+1` | Toggle the tab pane |
| `Alt+2` | Show the group's home browser, or hide the browser pane |
| `Alt+3` | Open Android, or bring it to the front |
| `F1` | Show the shortcut list |

## Command line

With kabelsalat running, a second invocation talks to it instead of opening a
second window:

    kabelsalat groups                      # uuid, name and tab count per group
    kabelsalat run -g web -- npm run dev   # new tab in the "web" group
    kabelsalat run -g newproj --create -- claude   # create "newproj" if missing
    kabelsalat rename newproj proj2        # rename an existing group
    kabelsalat browser -g web              # bring up "web"'s home browser, or print its CDP endpoint
    kabelsalat browser shop                # start the browser named "shop", or print its CDP endpoint
    kabelsalat browser list                # uuid, name, origin group, state, kind, endpoint per browser
    kabelsalat android -g web              # bring up Android in "web"'s pane, or print its ctl=/adb= lines
    kabelsalat overview root -g web docs   # draw "web"'s overview from the *.md files below docs/
    kabelsalat overview issues -g web      # print the overview's data issues, one per line
    kabelsalat resume                      # recreate saved claude sessions, no GUI (the boot unit)
    kabelsalat restart                     # restart the running GUI in place, e.g. after an upgrade

`--group` takes a group name or uuid; `--cwd` overrides the working directory,
which defaults to the caller's. For a remote group the command runs on its
host: `--cwd` is a path there (default: the remote home) and the caller's
directory is ignored. `--create` always makes a local group. Everything
after `--` is the command. The new tab does not steal focus. `run --create`
reuses a unique existing match, or else creates a new group named exactly
the given selector. `rename` refuses
to create a duplicate name and is a no-op if the name is unchanged. `browser`
takes the group from the caller's `KABELSALAT_GROUP` when `-g` is omitted; it
prints the endpoint of the group's home browser if it is already up,
otherwise brings it up — shown only if that group is the active one and no
other pane was open, never taking focus or changing the selected tab — and
prints nothing, the endpoint then appearing in the group's sessions as
`KABELSALAT_CDP`. `browser <name|uuid>` does the same for any browser by
name, except that it shows no pane area at all and the endpoint appears only
on its stdout: while the browser starts it prints a hint on stderr and
nothing on stdout, so run it again until it prints the endpoint. `browser
list` prints one tab-separated line per browser: uuid, name, origin group
(`-` when there is none), `running` or `stopped`, `persistent` or
`ephemeral`, and the endpoint (`-` without one). `android` does the same for the group's Android pane
(Waydroid) and, with a subcommand (`screenshot`, `tap`, `type`, `key`,
`resize`), drives it. `overview root` sets the directory a group's overview is
read from — resolved against the caller's directory, and it must exist —
or unsets it with `--clear`; `overview issues` prints the group's current data
issues, tab-separated (kind, node ids, file, detail), nothing when there are
none. Neither switches the group to its overview, changes the active group or
takes focus. Exit codes: 0 success, 1 not running, 2 usage (also an
`overview root` directory that does not exist), 3 no such group or browser,
ambiguous, remote (for `browser`, `android` and `overview`), or (for
`rename`) name already in use, 4 (for `resume`) tmux unavailable, (for
`android`) the pane refused the request, or (for `browser <name>`) the
browser is being deleted.

Claude Code learns this interface through the plugin below.

## Claude Code sessions

`Ctrl+Shift+C` opens a tab in the active group that runs `claude` instead of
a shell, in the active tab's directory. The same tracking applies to a
`claude` started by hand in any tab and to `kabelsalat run -- claude`.

Every 5 seconds, each local tab is matched against the `claude` processes on
this machine. Claude Code registers each interactive process in
`~/.claude/sessions/<pid>.json` (under `$CLAUDE_CONFIG_DIR` if set) with its
session id, working directory and process start time; kabelsalat reads that
registry, checks that the pid still belongs to the registered process, and
follows the process's parent chain up to a tab's pane shell. The session id
and directory of the match are saved with the tab in `state.json`. A new
session id after `/clear` is picked up the same way. A tab with a tracked
session is shown with a green tint in the tab list and the tab bar.

Codex is tracked the same way, with an orange tint. Codex keeps no registry of
running processes, so kabelsalat looks for processes holding a rollout file
open (`~/.codex/sessions/YYYY/MM/DD/rollout-<timestamp>-<uuid>.jsonl`,
found through `/proc/<pid>/fd`); the uuid is the session id and
`/proc/<pid>/cwd` the directory. Such a tab is resumed as
`codex resume <id>`. On a remote host the same lookup runs in the discovery
script and needs a Linux `/proc` and `ls`, `sort` and `readlink` there. A
codex tab is tagged in overview mode from its title only, not from a
transcript.

What the saved session is used for:

- When kabelsalat starts and a tab's tmux session is gone (after a reboot,
  or a killed server), the tab is recreated running
  `claude --resume <id>` in the saved directory instead of the shell.
- When a crashed tab is restarted, the same command is used.
- When `claude` exits, the tab forgets the session and is restored as a
  shell again. A crashed pane keeps it until it is restarted or closed.

Remote groups are handled on their host. Every 15 seconds, each connected
host runs a short POSIX `sh` script over the existing ssh connection: it
lists the host's kabelsalat panes, its process tree (`ps -eo pid=,ppid=`),
and the registry files under that host's `~/.claude`. The matching is done
locally on that output. The saved directory is a path on the host, and the
resume runs there. The script needs `sh`, `ps`, `awk`, `tr` and `printf` on
the host.

Limits:

- Codex tracking relies on codex holding its rollout file open while it
  runs; if a codex version stops doing that, the tab is not tracked.
- The registry is Claude Code's own, undocumented format (observed with
  Claude Code 2.1.x). A change to it would stop the tracking, not the app.
- Without tmux there is no tracking; a tab is then a plain shell.
- A session whose transcript no longer exists cannot be resumed; the tab
  then shows claude's exit code and offers a restart like any crashed tab.

## Resume agent sessions at boot

Optional, off by default. The primary menu (top right) → "Resume agent
sessions at boot…" installs a systemd user unit,
`~/.config/systemd/user/kabelsalat-resume.service`, that runs
`kabelsalat resume` once the user manager is up. With lingering enabled that
is right after boot, before anyone logs in; without it, at first login — the
dialog enables lingering along with the unit, and the menu entry's status
line says which of the two you have. The same dialog removes the unit again,
leaving lingering as it is. Nothing in your shell setup is touched either way.

`kabelsalat resume` starts the private tmux server the way the GUI does, then
recreates every saved tab that had a Claude Code or Codex session and whose
tmux session is gone, as `claude --resume <id>` / `codex resume <id>` in its
directory — behind a login
shell, so `PATH` and the rest of your profile apply. Plain shells are not
resumed. When the GUI starts it finds those sessions live and attaches to
them; a `claude` that could not start shows as a crashed tab like any other.
The GUI also hands the server its own environment on every launch, so shells
opened later see the desktop's variables rather than the boot environment.
Running `kabelsalat resume` while the GUI is up does nothing.

This needs an unencrypted home directory: an encrypted one is not mounted
before login, and the unit then does nothing (its `ConditionPathExists` on
`state.json` fails cleanly). The unit is rewritten on launch when the binary
moves or the template changes. `systemctl --user status
kabelsalat-resume.service` shows the last run, `journalctl --user -u
kabelsalat-resume.service` its output.

## Claude Code plugin

The agent skill ships as a Claude Code plugin, and this repository is its own
plugin marketplace. Inside Claude Code:

    /plugin marketplace add ThePixelPilgrim/kabelsalat
    /plugin install kabelsalat@kabelsalat

The skill teaches an agent to launch commands into groups via `kabelsalat run`,
to drive the group's embedded browser over CDP (see "Browser automation"
below, including its security note) and Firefox in its Android pane, and to
keep the group's overview current — `kabelsalat overview` plus the node file
format in `skills/kabelsalat/overview-format.md`, which an agent in any
repository can adopt from that page alone. Plugin versions follow tagged
releases — `/plugin update` picks up a release, not every commit.

For hacking on the skill itself, `scripts/install-skill.sh` symlinks
`skills/kabelsalat` into `~/.claude/skills/` — a dev-mode shortcut, not the
supported install path.

## Remote groups

`Ctrl+Shift+H` (or the server button above the tab list) creates a group on
another machine. Enter any ssh destination — `user@host`, an alias from
`~/.ssh/config`, or `ssh://user@host:port`. The group's tabs are tmux
sessions on a kabelsalat-owned server on that host (`tmux -L kabelsalat`),
reached over one ssh connection per host, so they survive the GUI exactly like
local tabs. A group's host is fixed; tabs cannot be moved between hosts.

- **Login:** key-based, or through a graphical askpass program if one is
  installed (`$SSH_ASKPASS`, `gnome-ssh-askpass`/`ssh-askpass` from
  `openssh-askpass` or `ssh-askpass-gnome`, `ksshaskpass`,
  `lxqt-openssh-askpass`) — at most one prompt per host and start. kabelsalat
  never prompts in a terminal; without askpass, a host that wants a password
  or an unknown host key is refused with instructions (e.g. run `ssh <host>`
  once to accept its key).
- **Disconnects:** when the connection drops, every tab of that host shows a
  page with the reason and a **Reconnect** button (within about 45 s of the
  network going away). kabelsalat retries in the background and reconnects
  on its own once the host is back, as long as logging in needs no password
  or passphrase — it never pops up a prompt unasked. Tabs closed while
  disconnected are killed on the host after the next successful connect.
- **Requirements:** OpenSSH 8.4 or newer here, tmux 3.2 or newer on the host.
- **Local-only features:** the browser pane runs on this computer, and its
  CDP variables (`KABELSALAT_CDP`, `PLAYWRIGHT_MCP_CDP_ENDPOINT`) and
  `KABELSALAT_GROUP` are not exported into remote tabs. Claude Code
  sessions in remote tabs are tracked and resumed on the host (see "Claude
  Code sessions").
- **Sharing a host:** every kabelsalat installation and version shares the one
  `tmux -L kabelsalat` server per remote user, but only ever attaches its own
  sessions; unknown sessions there are ignored, never adopted.
- **Logout survival on the host** depends on that host: if its logind kills a
  user's processes when the last session ends (`KillUserProcesses=yes`), run
  `loginctl enable-linger` there, as for local sessions.
- **Downgrading** to a kabelsalat without remote groups turns them into local
  groups (their tabs are respawned as local shells) and leaves the remote
  sessions running on the host. Find them with
  `ssh <host> tmux -L kabelsalat ls`; attach with `tmux -L kabelsalat attach
  -t ks-<uuid>` or remove them with `tmux -L kabelsalat kill-server`.

The ssh control sockets live in `$XDG_RUNTIME_DIR/kabelsalat/ssh/`; quitting
kabelsalat closes the connections but leaves the remote sessions running.

## Requirements

- Rust 1.85 or newer (edition 2024)
- GTK 4.18, libadwaita 1.5 and VTE 0.82 or newer, including development headers
- Optional: tmux 3.2 or newer for crash-safe sessions (fully usable without)
- Optional: OpenSSH 8.4 or newer for remote groups (tmux 3.2 or newer on
  each remote host)

On Fedora:

```sh
sudo dnf install gtk4-devel libadwaita-devel vte291-gtk4-devel tmux
```

On Debian/Ubuntu:

```sh
sudo apt install libgtk-4-dev libadwaita-1-dev libvte-2.91-gtk4-dev tmux
```

## Installation

This is not published on crates.io. Install it straight from the repository:

```sh
cargo install --git https://github.com/ThePixelPilgrim/kabelsalat
```

The binary lands in `~/.cargo/bin/kabelsalat`.

Or build from a checkout:

```sh
git clone https://github.com/ThePixelPilgrim/kabelsalat
cd kabelsalat
cargo build --release
./target/release/kabelsalat
```

## Behaviour notes

### Restart after an update

When the `kabelsalat` binary on disk is replaced while the app runs — a
`cargo install`, a rebuild — a **Restart** button appears in the header bar
once the new file has stopped changing; "Restart kabelsalat" in the primary
menu does the same at any time, and so does `kabelsalat restart` from a
shell (exit 4 when the binary is gone from where the app was started). The
restart replaces the process in place:
tabs, groups and everything running in them stay (they live on the tmux
server), browser and Android panes restart as on any start, and an ephemeral
browser loses its profile as it does when it stops. The window comes back
with its size and its maximised or fullscreen state. Under
[niri](https://github.com/YaLTeR/niri) it also returns to its workspace and
output, its width, its floating position, and — as the focused window, which
it is when the button is clicked and need not be for `kabelsalat restart` —
its column and its row in a shared column. niri reports widths in pixels only, so a preset proportion comes back
as a fixed width, and whether a column was tabbed is not restored. The window
first appears where the compositor opens it and is then moved. The sidebar
width and each group's selected pane (a browser or Android) are kept across
every start, not only this one; see [Shared browsers](#shared-browsers).

Each tab runs the shell from `$SHELL`, falling back to `/bin/bash`. When a
shell exits with a non-zero status the tab is marked with the exit code
instead of closed, so the output stays readable; a restart button reruns the
shell in place.

`Ctrl+Shift+R` opens the active group's settings: its name, and the URL a
freshly launched browser pane in that group starts on. Leave the URL empty for
whatever Chromium opens by itself. A bare host gets `http://` filled in, so
`localhost:3000` is enough; `https://…` and `file:///…` are taken as typed, and
anything else — another scheme, or something that would reach the browser as a
command-line flag — is refused with the reason under the entry, with Apply
disabled until it is fixed.

Editing that URL never touches a browser that is already running: it is a launch
argument, not navigation, and a relaunched pane restores its own session instead
of stacking another copy of the default tab on top of it. So a group that
already has a browser picks up a new default only after **Close browser** and
a fresh `Alt+2`. A browser starts on the default URL of a group whose home it
is, else on that of the group it was created in. Closing an ephemeral browser
deletes its profile (see "Persistent browser profiles").

### Shared browsers

Browsers are not tied to a group. Every running browser (and Android, once
it runs) is a tab in one pane strip that every group shows, with one split
width for the whole window. Each group remembers which tab it shows and
whether its pane area is visible; a group that has not picked a tab shows its
home browser. The tab it shows is kept across a restart when that tab comes
back with it (a browser that is started again, or Android in the group that
owns it); otherwise the group shows its home again.

- **Home browser.** A group's home is the browser its terminals get as
  `KABELSALAT_CDP`. In the active group its tab reads `<name> · home`, with a
  tooltip saying so. `Alt+2` shows the area with the home selected, and
  starts the home if it is stopped. A group without a home gets one on its
  first `Alt+2` (or `kabelsalat browser`): a persistent browser whose name is
  the group's name is adopted, otherwise a new ephemeral browser is created
  under the group's name (`web 2` and so on if that is taken). Several groups
  can share a home this way. A group without a name never adopts: it always
  gets a new ephemeral browser named `browser` (or `browser 2` and so on).
- **The `+` menu** at the end of the strip, and the same menu in the header
  bar's browser popover (reachable while no pane is shown): **New browser…**
  creates an ephemeral browser under a name you choose and shows it; below
  it the stopped persistent browsers are listed by the group they were
  created in ("No group" once that group is gone), each with **Start**,
  **Rename…**, **Save baseline** / **Update baseline…**, **Reset to
  baseline…** and **Delete completely…**. Neither **New browser…** nor
  **Start** changes any group's home.
- **The tab menu** (right-click a browser tab) acts on that tab's browser:
  **Rename…**, **Save baseline** / **Update baseline…**, **Reset to
  baseline…**, **Delete completely…** and **Close browser**.
- **Names** are unique, case-sensitive, not empty, without tabs or line
  breaks, do not start with `-`, and are not `list`; the dialogs say what is
  wrong while you type. Renaming a group does not rename the browsers created
  in it or its home. Older browsers keep whatever name they had until
  renamed; an empty one shows as `browser <first 8 characters of its uuid>`.
- **Markers.** The tab's icon is a dot in the colour of the group the browser
  was created in (grey when there is none or it is gone); a lock next to the
  title marks a persistent browser.
- **Closing a browser** (its close button or **Close browser**) stops it for
  every group, also when it is another group's home: that group's terminals
  lose `KABELSALAT_CDP`, and its next `Alt+2` restarts a persistent home or
  finds a new one for an ephemeral home. There is no confirmation.
- **Removing a group** (closing its last tab) does not end a browser created
  in it that another group still has as its home or has selected (picked its
  tab there): that browser stays, under "no group". A tab that is merely
  open in the shared strip does not keep it. Otherwise an ephemeral browser
  created there ends and a persistent one is stopped.
- **The header popover** shows the active group's home endpoint
  ("This group's browser (KABELSALAT_CDP)") with a copy button, above the
  start menu.
- **At start-up** the persistent browsers that were open at exit come back in
  their old strip order (the active group's first), together with the homes
  of the groups that had their home open (an ephemeral home comes back as a
  new browser; other ephemeral browsers do not come back). The active group's
  area is shown again if it was shown at exit and the tab it showed comes
  back, and that tab's browser starts first; every other group's area comes
  back hidden.

### Persistent browser profiles

A new browser is **ephemeral** until you save a baseline. Its profile is
deleted when you choose **Close browser** or **Delete completely…**, when
Chromium dies, when it publishes no CDP endpoint within about 10 seconds,
when its start fails, when the group it was created in is removed while no
other group uses it, and when the app exits. Nothing restarts a browser that
died.

Browsers from before this version (one profile per group) are kept as
**persistent** browsers without a baseline when you upgrade: they show the
lock, and **Reset to baseline…** stays unavailable until you save one. If the
old profile cannot be moved to its new place (for example because
`browsers/` is a link to another file system), that browser does not start;
the notice names the old directory and its target,
`…/browser-profiles/<uuid>/profile`, and moving the directory there by hand
fixes it.

Three actions live in the right-click menu of a running browser's tab; a
stopped persistent browser has no tab, so then its submenu in the `+` menu
(or the header popover's start menu) offers them. Right after the app starts
they, **New browser…** and **Start** are unavailable for a moment, until the
leftover processes and files of the last run have been cleaned up.

- **Save baseline** copies the profile (logins, cookies) aside as the
  baseline, and the browser becomes persistent at once. Once a baseline exists
  the entry reads **Update baseline…**, asks for confirmation, and replaces
  the old baseline for good.
- **Reset to baseline…** replaces the profile with a copy of the baseline.
  Only offered when a baseline exists; asks for confirmation.
- **Delete completely…** removes the profile, the baseline and the browser
  itself, after confirmation (also an old per-group profile it still waits
  for, see above). If a persistent browser's directory
  cannot be moved aside, a notice names it.

A lock next to a browser tab's title marks a persistent browser. **Close
browser** stops a persistent browser but keeps its profile; `Alt+2` (for a
home) or **Start** in the `+` menu starts it again from where it left off. Only **Delete completely** removes a persistent profile; no
crash, restart or removed group does. Save and reset restart Chromium, and the
browser tab is gone while that happens. The profiles live under
`$XDG_STATE_HOME/kabelsalat/browser-profiles/`.

### Screenshot into the terminal

The camera button in the header bar captures the page the active group shows
(its selected browser, or Android) and puts the image on the clipboard, then presses `Ctrl+V` in the tab it was
started from — so a `claude` running there stages the screenshot and you type
your question next to it. It works while the pane is hidden, and is greyed out
when that page is not running.

Two consequences worth knowing: it **replaces the clipboard contents**, like
any other copy action, and the keystroke goes to whatever is running in that
tab — a shell rather than an agent sees a plain `Ctrl+V`, exactly as if you had
pressed it yourself. If you switch tabs while the capture is still in flight,
the paste is skipped and the screenshot only lands on the clipboard.

### Overview mode

The "Terminals | Overview" toggle in the header bar swaps the active group's
terminal area for a map of its work; the sidebar and the browser or Android
pane stay. The mode is remembered per group, so switching groups brings back
whichever view each one was in, and activating a tab — in the sidebar, or by
clicking it on the map — switches back to Terminals and shows it. The map is
read from Markdown files with YAML frontmatter below one directory of the
project, set with `kabelsalat overview root`; the format is documented for
agents in [skills/kabelsalat/overview-format.md](skills/kabelsalat/overview-format.md).
A group without a root shows an empty state naming that command, linking the
format page and listing what a repository needs for the overview; a root
that holds no node file shows the same checklist under "No node files below
the root"; a root that is missing or unreadable shows the path and the
error, and nothing else in the group is affected. While the map is up, the
`?` button next to the zoom controls shows the checklist. The root is read
on a worker thread, so a large directory never stalls the window; the page
says "Reading the overview root" until the map is ready. Remote groups have
no overview in this version — their toggle is insensitive, with a tooltip
saying so.

Which tab works on which node is inferred, not written by anyone: when a
tab's recent work changes, kabelsalat hands the new part of its `claude`
transcript (or just the tab title, for other tabs) to a small model and keeps
the answer in the tab's tmux session as `KABELSALAT_LINKS` (a JSON object with
the linked nodes, their roles and an activity line) and `KABELSALAT_TAG_MARK`
(how far the transcript was read). Nothing is written to the repository or
to `state.json`, and the tags survive a GUI restart with the tmux server. The
model command comes from `$XDG_CONFIG_HOME/kabelsalat/overview.json`, key
`tagger_command` (an argv array; default
`["claude", "-p", "--model", "haiku", "--output-format", "json"]`), and key
`roles` overrides the default role list `planning`, `implementing`,
`researching`, `related`; a missing file means defaults. Data issues — an
unparsable file, a duplicate id, a reference to a node that does not exist, a
parent cycle, or a tab working on two nodes with no edge between them — are
listed in a tray on the map, each with a **Resolve** button that opens a
`claude` tab in the group with the issue and the files involved, under the
same no-focus rules as `kabelsalat run`.

Without tmux (or tmux < 3.2) the overview works, but the tags live in memory
and are lost on restart. Without a working tagger command the overview works
without tab links, and the empty tab panels say that tagging is unavailable.

### Browser automation (CDP)

Each browser exposes an **unauthenticated** Chrome DevTools Protocol
endpoint on loopback. CDP grants full control of that browser profile —
cookies, sessions, arbitrary navigation and script execution — and any process
running as any user on this machine can connect to it. This is a deliberate,
documented interim state; a token-authenticated broker is planned.

Terminals in a group receive its home browser's endpoint as `KABELSALAT_CDP`
and `PLAYWRIGHT_MCP_CDP_ENDPOINT` (both `http://127.0.0.1:<port>`), plus
`KABELSALAT_GROUP` (the group's uuid); a remote group's terminals get no
endpoint. Every other browser's endpoint is printed by `kabelsalat browser
<name>`. Because a running shell's environment is frozen at spawn, the live
values are always available from tmux:

    tmux show-environment KABELSALAT_CDP

An agent whose group has no browser yet asks for one with `kabelsalat
browser`. Nothing restarts a crashed browser, so the same command brings it
back. A browser keeps its CDP port across every restart within one app
session — save, reset, and for a persistent browser also **Close browser**
and `Alt+2` or a restart after Chromium died (an ephemeral one is gone then,
and its successor is a new browser) — but the port changes after an app
restart or a CDP timeout (and can when another process takes it meanwhile);
re-resolve the endpoint with `kabelsalat browser` when a connection fails. A
persistent profile stays logged in, so the unauthenticated endpoint exposes
those logins to any local process.

The tmux server keeps running after the last tab closes (this is what makes
the crash and logout guarantees work). To stop it entirely:
`tmux -S "$XDG_RUNTIME_DIR/kabelsalat/tmux.sock" kill-server`.

The design is documented in
[docs/superpowers/specs/2026-07-22-tmux-persistence-design.md](docs/superpowers/specs/2026-07-22-tmux-persistence-design.md).

## License

MIT — see [LICENSE](LICENSE).

[libadwaita]: https://gnome.pages.gitlab.gnome.org/libadwaita/
