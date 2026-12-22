//! Layout persistence and startup reconciliation (pure logic only).
//!
//! Serializes the presentation model (groups, tabs, active tab, sidebar) to
//! `<state_dir>/state.json` atomically, and computes a reconciliation plan
//! between saved state and live tmux sessions as plain data — no GUI, no tmux
//! calls here.

use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Default divider position (px from the left) of the terminal/browser split.
pub const DEFAULT_BROWSER_SPLIT: f64 = 800.0;

/// A tab group as persisted: stable id, display name, palette color index.
///
/// `PartialEq` only, not `Eq`: `browser_split` is a float.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedGroup {
    /// Stable UUID assigned at group creation, in the same hyphenated v4 form
    /// as `SavedTab::uuid`. Group *ids* are reused (the next id is
    /// `max(id) + 1`, so deleting the highest group hands its id to the next
    /// one), therefore anything that owns per-group data must key off this uuid,
    /// never off `id`. The browser profile is not such data: profiles are keyed
    /// by browser uuid under `browser-profiles/`, and `SavedGroup.browser`
    /// links a group to one.
    /// `serde(default)` so state files predating this field load with an empty
    /// string; `load()` backfills a fresh uuid for every such group.
    #[serde(default)]
    pub uuid: String,
    pub id: usize,
    pub name: String, // empty = unnamed, no header shown
    pub palette: usize,
    /// Whether this group's home browser should run (it wanted to run at the
    /// save, or its start was queued): the restore starts it. Restored
    /// browsers are spawned fresh; Chromium restores its own session from the
    /// profile directory. Whether the area was visible is `area_visible`.
    /// `serde(default)` so older state files load with `false` (no browser).
    #[serde(default)]
    pub browser_open: bool,
    /// Divider position of the terminal/browser split, in pixels.
    /// `serde(default)` so older state files load with the default split.
    #[serde(default = "default_browser_split")]
    pub browser_split: f64,
    /// Where a freshly launched browser for this group starts. `None` = whatever
    /// Chromium opens on its own. Only consulted for a launch into a *fresh*
    /// profile; a launch that resumes an existing profile restores that session
    /// instead, so a crash or a restart never stacks another copy of this tab.
    #[serde(default)]
    pub default_url: Option<String>,
    /// The ssh destination this group's tabs run on, handed to ssh verbatim
    /// (`user@host`, a `~/.ssh/config` alias, `ssh://user@host:port`). `None`
    /// is this computer. `serde(default)` so older state files load every
    /// group as local. Every tab of the group runs on this host; a tab's own
    /// host is always its group's.
    #[serde(default)]
    pub host: Option<String>,
    /// The directory whose `*.md` nodes this group's overview draws. `None` =
    /// no root set, the overview shows its empty state. The root is local
    /// even for a remote group. `serde(default)` so older state files load
    /// with no root.
    #[serde(default)]
    pub overview_root: Option<PathBuf>,
    /// Whether this group shows the overview instead of its terminals.
    /// `serde(default)` so older state files load every group in terminal
    /// mode.
    #[serde(default)]
    pub overview_mode: bool,
    /// Written by 0.9.0 only: whether the Android pane, not the browser, was
    /// in front of this group's pane area. Still read (`true` means Android
    /// was selected, see [`SavedGroup::saved_selection`]), never written.
    /// `serde(default)` so other state files load with `false`.
    #[serde(default, skip_serializing)]
    pub android_front: bool,
    /// The page of the shared pane host this group had selected at the save:
    /// Android or a browser by uuid. `None` = no explicit choice (the
    /// restore resolves to the home). Applied at start-up only when that
    /// page comes back (see [`restored_selection`]). `serde(default)` so
    /// older state files load with none.
    #[serde(default)]
    pub selected: Option<PaneKind>,
    /// Whether this group's pane area was visible at the save, whichever
    /// page it showed. `None` in files written before it was saved: there
    /// `browser_open` stands in, which said whether the home was open
    /// (see [`SavedGroup::area_was_visible`]). `serde(default)`.
    #[serde(default)]
    pub area_visible: Option<bool>,
    /// The uuid of the browser this group shows, a directory under
    /// `<state_dir>/browser-profiles/`. `None` = no browser linked yet.
    /// `serde(default)` so older state files load unlinked.
    #[serde(default)]
    pub browser: Option<String>,
}

fn default_browser_split() -> f64 {
    DEFAULT_BROWSER_SPLIT
}

impl SavedGroup {
    /// A group with a freshly generated uuid and the default split.
    pub fn new(id: usize, name: String, palette: usize) -> Self {
        Self {
            uuid: new_uuid(),
            id,
            name,
            palette,
            browser_open: false,
            browser_split: DEFAULT_BROWSER_SPLIT,
            default_url: None,
            host: None,
            overview_root: None,
            overview_mode: false,
            android_front: false,
            selected: None,
            area_visible: None,
            browser: None,
        }
    }

    /// What this group had selected at the save: `selected`, else Android
    /// when a 0.9.0 file says Android was in front. Pure.
    pub fn saved_selection(&self) -> Option<PaneKind> {
        self.selected
            .clone()
            .or_else(|| self.android_front.then_some(PaneKind::Android))
    }

    /// Whether the pane area was visible at the save: `area_visible`, else
    /// (an older file) `browser_open`. Pure.
    pub fn area_was_visible(&self) -> bool {
        self.area_visible.unwrap_or(self.browser_open)
    }
}

/// Generate a random UUID string in the same shape as the tab uuids
/// (`xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx`, lowercase hex, RFC 4122 v4).
///
/// Kept pure: no GTK, no processes. Entropy comes from `RandomState`, which the
/// std library seeds per process from the OS, mixed with a monotonically
/// increasing counter and the wall clock so that repeated calls within one
/// process never collide.
pub fn new_uuid() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hash as _, Hasher as _};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let word = || {
        let mut hasher = RandomState::new().build_hasher();
        COUNTER.fetch_add(1, Ordering::Relaxed).hash(&mut hasher);
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
            .hash(&mut hasher);
        hasher.finish()
    };
    let (hi, lo) = (word(), word());
    // Set the version (4) and variant (RFC 4122) bits.
    let hi = (hi & 0xffff_ffff_ffff_0fff) | 0x0000_0000_0000_4000;
    let lo = (lo & 0x3fff_ffff_ffff_ffff) | 0x8000_0000_0000_0000;
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        (hi >> 32) as u32,
        (hi >> 16) as u16,
        hi as u16,
        (lo >> 48) as u16,
        lo & 0xffff_ffff_ffff,
    )
}

/// A tab as persisted. Order within the containing vec is the display order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTab {
    pub uuid: String, // stable UUID assigned at tab creation, names the tmux session
    pub group: usize,
    pub title: String,
    /// When this tab last saw *meaningful* activity (strict `Esc`/`Enter` input
    /// or an actual title change), as unix seconds. Stored as `u64` rather than
    /// `SystemTime` because serde encodes the latter as a nested struct, and
    /// this file's on-disk format is meant to stay hand-readable.
    /// `serde(default)` so state files predating the field load as `None`; the
    /// app seeds those with "now", once — tmux has no per-pane last-input or
    /// last-title-change to recover the real value from, so the persisted
    /// timestamp is the only truthful seed there is.
    #[serde(default)]
    pub last_activity: Option<u64>,
    /// The tab's title as of the last stamp, kept as the dedupe anchor across
    /// restarts. VTE's title signal fires on every title *write*, including
    /// writes of an unchanged string, so "did anything change?" is always an
    /// app-side comparison against this value. Persisting it stops the
    /// attach-time title re-emission from stamping every tab fresh on startup.
    #[serde(default)]
    pub last_title: Option<String>,
    /// The agent session (Claude Code or Codex) last seen running in this
    /// tab, if any; the key stays `claude` for files written before codex
    /// support. Kept current by the app's discovery tick; when the tab's tmux
    /// session is gone at startup (a reboot), the tab comes back as
    /// `claude --resume <id>` / `codex resume <id>` in that directory instead
    /// of a plain shell.
    #[serde(default)]
    pub claude: Option<AgentSession>,
}

/// Which coding agent a tracked session belongs to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    #[default]
    Claude,
    Codex,
}

impl AgentKind {
    /// The program name, as the user types it and as logs name it.
    pub fn name(&self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
        }
    }

    fn is_claude(&self) -> bool {
        *self == AgentKind::Claude
    }
}

/// An agent session (Claude Code or Codex), as discovered in a tab: enough
/// to resume it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSession {
    /// The session id the agent's resume command takes.
    pub id: String,
    /// The directory the agent ran in. Sessions are stored per project, so a
    /// resume has to start there.
    pub cwd: PathBuf,
    /// Absent on disk for claude, so files written before codex support load
    /// unchanged and claude tabs keep their old shape.
    #[serde(default, skip_serializing_if = "AgentKind::is_claude")]
    pub kind: AgentKind,
}

impl AgentSession {
    pub fn claude(id: String, cwd: PathBuf) -> Self {
        Self {
            id,
            cwd,
            kind: AgentKind::Claude,
        }
    }

    pub fn codex(id: String, cwd: PathBuf) -> Self {
        Self {
            id,
            cwd,
            kind: AgentKind::Codex,
        }
    }

    /// The command that brings this session back.
    pub fn resume_argv(&self) -> Vec<String> {
        match self.kind {
            AgentKind::Claude => vec!["claude".into(), "--resume".into(), self.id.clone()],
            AgentKind::Codex => vec!["codex".into(), "resume".into(), self.id.clone()],
        }
    }
}

/// A remote session still to be killed: its tab was closed, and its host has
/// not confirmed the kill yet — because it was unreachable, or because the app
/// quit first. Remote hosts never adopt sessions, so without this entry the
/// session would run forever. Flushed after the next successful connect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingKill {
    pub host: String,
    /// The closed tab's uuid; its session is `ks-<uuid>`.
    pub uuid: String,
}

// sdlint: implements StateFile
/// The whole persisted presentation model.
///
/// `PartialEq` only, not `Eq`: `SavedGroup::browser_split` is a float.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedState {
    pub groups: Vec<SavedGroup>,
    pub tabs: Vec<SavedTab>,
    pub active: Option<String>, // uuid of the active tab
    pub sidebar_visible: bool,
    /// Whether the user permanently dismissed the linger (logout survival)
    /// warning. `serde(default)` so state files predating this field load
    /// with `false` (warning still shown).
    #[serde(default)]
    pub linger_warning_dismissed: bool,
    /// How the sidebar orders the tabs of a group. `serde(default)` so older
    /// state files load with the activity ordering.
    #[serde(default)]
    pub sidebar_order: SidebarOrder,
    /// Remote sessions whose tabs are closed but whose kill the host has not
    /// confirmed yet. `serde(default)` so older state files load with none.
    #[serde(default)]
    pub pending_kills: Vec<PendingKill>,
    /// The uuid of the group whose Android pane was open (or still queued
    /// for restore) at the last save. One per machine, so one owner.
    /// `serde(default)` so older state files load with none.
    #[serde(default)]
    pub android_owner: Option<String>,
    /// Divider position of the terminal/pane split, in pixels, one for the
    /// whole app. `None` = a file written before the split was global: the
    /// saved active group's `SavedGroup::browser_split` stands in.
    /// `serde(default)` so older state files load with `None`.
    #[serde(default)]
    pub browser_split: Option<f64>,
    /// The uuids of the browsers that wanted to run at the save, in tab-strip
    /// order (see [`restore_starts`]). `None` = a file written before
    /// browsers were shared: only the groups' homes are restored.
    /// `serde(default)` so older state files load with `None`.
    #[serde(default)]
    pub open_browsers: Option<Vec<String>>,
    /// Width of the sidebar in pixels. `serde(default)` so older state files
    /// load with none, which is the built-in width.
    #[serde(default)]
    pub sidebar_width: Option<i32>,
}

/// Sidebar ordering of a group's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarOrder {
    /// Most recent activity on top; the persisted vec order is ignored for
    /// display, which makes drag-and-drop within a group meaningless.
    #[default]
    Activity,
    /// The persisted vec order: new tabs on top of their group, drag-and-drop
    /// rearranges freely.
    Manual,
}

impl Default for SavedState {
    fn default() -> Self {
        Self {
            groups: Vec::new(),
            tabs: Vec::new(),
            active: None,
            sidebar_visible: true,
            linger_warning_dismissed: false,
            sidebar_order: SidebarOrder::default(),
            pending_kills: Vec::new(),
            android_owner: None,
            browser_split: None,
            open_browsers: None,
            sidebar_width: None,
        }
    }
}

impl SavedState {
    /// Give every group a non-empty, unique uuid. Groups loaded from a state
    /// file written before uuids existed have an empty one; a duplicate can
    /// only come from a hand-edited or externally merged file. Both get a
    /// fresh uuid so the browser profile keys stay one-to-one with groups.
    ///
    /// Returns whether any uuid was actually minted. A `true` here means the
    /// in-memory state no longer matches the file on disk, and the caller must
    /// get it persisted before anything keys destructive work (the browser
    /// profile sweep) off these uuids.
    pub fn ensure_group_uuids(&mut self) -> bool {
        let mut backfilled = false;
        let mut seen: Vec<String> = Vec::with_capacity(self.groups.len());
        for group in &mut self.groups {
            if group.uuid.is_empty() || seen.contains(&group.uuid) {
                group.uuid = new_uuid();
                backfilled = true;
            }
            seen.push(group.uuid.clone());
        }
        backfilled
    }
}

/// `$XDG_STATE_HOME/kabelsalat`, falling back to `~/.local/state/kabelsalat`.
pub fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default();
            home.join(".local/state")
        });
    base.join("kabelsalat")
}

/// Default location of the state file.
pub fn state_file() -> PathBuf {
    state_dir().join("state.json")
}

/// Atomically write `state` to `path`: temp file in the same directory, then
/// rename over the target. Creates parent directories as needed.
pub fn save(state: &SavedState, path: &Path) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(".state.json.tmp");
    let json = serde_json::to_vec_pretty(state).expect("state is always serializable");
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&json)?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

/// What [`load_detailed`] found, beyond the state itself.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadOutcome {
    pub state: SavedState,
    /// At least one group got a freshly minted uuid during this load, so the
    /// returned state differs from the file on disk. Until it is written back
    /// successfully, these uuids are not stable across restarts.
    pub uuids_backfilled: bool,
}

/// Load state from `path`. A missing file yields the empty default. A corrupt
/// file is renamed aside (to `<path>.corrupt`) and also yields the default —
/// running shells must never be lost over a bad JSON file.
pub fn load(path: &Path) -> SavedState {
    load_detailed(path).state
}

/// [`load`], plus whether group uuids had to be backfilled. Callers that key
/// destructive work off the uuids must use this and check `uuids_backfilled`.
pub fn load_detailed(path: &Path) -> LoadOutcome {
    let default = |uuids_backfilled: bool| LoadOutcome {
        state: SavedState::default(),
        uuids_backfilled,
    };
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(_) => return default(false),
    };
    match serde_json::from_slice::<SavedState>(&data) {
        Ok(mut state) => {
            // Backfill uuids for groups written before the field existed.
            let uuids_backfilled = state.ensure_group_uuids();
            LoadOutcome {
                state,
                uuids_backfilled,
            }
        }
        Err(_) => {
            let aside = path.with_extension("json.corrupt");
            let _ = fs::rename(path, &aside);
            default(false)
        }
    }
}

/// A live session whose pane has died (shell exited non-zero while detached).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadPane {
    pub uuid: String,
    pub exit_code: i32,
}

/// A saved tab with a live backing session: recreate the tab and attach.
/// `dead_exit` is set when the pane is dead — restore in crashed state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachTab {
    pub tab: SavedTab,
    pub dead_exit: Option<i32>,
}

/// A live session with no saved tab: adopt into the "Recovered" group so no
/// live shell is ever invisible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanTab {
    pub uuid: String,
    pub dead_exit: Option<i32>,
}

/// The startup reconciliation plan, as plain data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcilePlan {
    /// Saved tabs with a live session, in saved order.
    pub attach: Vec<AttachTab>,
    /// Saved tabs without a live session: recreate and spawn a fresh shell.
    pub respawn: Vec<SavedTab>,
    /// Live sessions absent from state, in the order given by `live`.
    pub adopt: Vec<OrphanTab>,
}

/// Where a freshly created tab belongs so that the sidebar reads newest
/// first: directly before the group's current first tab, or at the end when
/// the group has no tabs yet (group blocks are rendered per group, so the
/// position among other groups' tabs does not matter). `tab_groups` is the
/// group id of every existing tab in display order.
pub fn newest_first_index(tab_groups: &[usize], group: usize) -> usize {
    tab_groups
        .iter()
        .position(|g| *g == group)
        .unwrap_or(tab_groups.len())
}

/// Why a string cannot be used as an ssh destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostError {
    Empty,
    /// Whitespace or a control character.
    BadCharacter,
    /// A leading `-`, which ssh would parse as an option.
    LeadingDash,
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HostError::Empty => {
                "Enter a host, e.g. user@example.com or an alias from ~/.ssh/config."
            }
            HostError::BadCharacter => "A host can't contain spaces or control characters.",
            HostError::LeadingDash => {
                "A host can't start with '-': ssh would read it as an option."
            }
        })
    }
}

/// Check a group's host before it is stored. The destination is otherwise
/// passed to ssh verbatim, so this only rejects what cannot be one argument:
/// nothing, whitespace or control characters, and a leading `-`.
pub fn validate_host(host: &str) -> Result<(), HostError> {
    if host.is_empty() {
        return Err(HostError::Empty);
    }
    if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(HostError::BadCharacter);
    }
    if host.starts_with('-') {
        return Err(HostError::LeadingDash);
    }
    Ok(())
}

/// May a tab move from a group on `src_host` into one on `dest_host`? Tabs
/// cannot change hosts — their session lives on one tmux server — so only a
/// move within one host (or within this computer, `None`) is allowed. Gates
/// the move picker, both sidebar drops, and their drag feedback.
pub fn drop_allowed(src_host: Option<&str>, dest_host: Option<&str>) -> bool {
    src_host == dest_host
}

/// The age bucket an elapsed time (seconds) falls in, as the bucket's lower
/// bound: `0` for anything under a minute, then whole minutes, hours and
/// days — exactly the granularity the age prefix labels show. Both the
/// labels and the activity sort derive from this, so the sort never puts a
/// tab above one whose label reads younger.
pub fn age_bucket(elapsed_secs: u64) -> u64 {
    let unit = match elapsed_secs {
        0..60 => return 0,
        60..3600 => 60,
        3600..86_400 => 3600,
        _ => 86_400,
    };
    elapsed_secs / unit * unit
}

/// Display order for the activity sort: indices into `elapsed_secs` (each
/// tab's time since its last activity, in vec order), youngest first by age
/// bucket (`age_bucket`). Tabs that both read "now" keep their vec order — a
/// burst of output in two busy tabs must not make them flap. Older ties are
/// broken by the raw elapsed time, so two idle tabs keep one order for good
/// instead of swapping each time one of them crosses a bucket boundary.
pub fn activity_order(elapsed_secs: &[u64]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..elapsed_secs.len()).collect();
    order.sort_by_key(|&i| {
        let secs = elapsed_secs[i];
        match age_bucket(secs) {
            0 => (0, 0),
            bucket => (bucket, secs),
        }
    });
    order
}

/// One sidebar group as keyboard navigation sees it: its tabs in display
/// order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavGroup {
    pub tabs: Vec<usize>,
}

/// The tab Ctrl-Page_Up/Down (`step` = ±1) lands on from `active`, walking
/// the tabs as one list from the first tab of the first group down to the
/// last tab of the last group: a step inside the active group moves one
/// row; a step past its last tab lands on the next non-empty group's first
/// tab, a step back past its first tab on the previous group's last tab,
/// wrapping around at both ends. A lone group wraps within itself. `None`
/// when `active` is in no group.
pub fn nav_target(groups: &[NavGroup], active: usize, step: isize) -> Option<usize> {
    let (g, pos) = groups.iter().enumerate().find_map(|(g, group)| {
        group
            .tabs
            .iter()
            .position(|&t| t == active)
            .map(|pos| (g, pos))
    })?;
    let len = groups[g].tabs.len() as isize;
    let next = pos as isize + step;
    if (0..len).contains(&next) {
        return Some(groups[g].tabs[next as usize]);
    }
    let count = groups.len() as isize;
    let mut h = g as isize;
    for _ in 0..count {
        h = (h + step.signum()).rem_euclid(count);
        if h == g as isize {
            // Every other group is empty (or there is only one): wrap inside.
            return Some(groups[g].tabs[next.rem_euclid(len) as usize]);
        }
        let tabs = &groups[h as usize].tabs;
        if let Some(&tab) = if step > 0 { tabs.first() } else { tabs.last() } {
            return Some(tab);
        }
    }
    None
}

/// Pure reconciliation of saved state against the live session list.
/// `live` holds the tab UUIDs of running `ks-<uuid>` sessions; `dead` the
/// subset whose pane has died, with the shell's real exit code.
pub fn reconcile(saved: &SavedState, live: &[String], dead: &[DeadPane]) -> ReconcilePlan {
    let dead_exit = |uuid: &str| dead.iter().find(|d| d.uuid == uuid).map(|d| d.exit_code);
    let mut plan = ReconcilePlan::default();
    for tab in &saved.tabs {
        if live.contains(&tab.uuid) {
            plan.attach.push(AttachTab {
                tab: tab.clone(),
                dead_exit: dead_exit(&tab.uuid),
            });
        } else {
            plan.respawn.push(tab.clone());
        }
    }
    for uuid in live {
        if !saved.tabs.iter().any(|t| t.uuid == *uuid) {
            plan.adopt.push(OrphanTab {
                uuid: uuid.clone(),
                dead_exit: dead_exit(uuid),
            });
        }
    }
    plan
}

/// The host a saved group's tabs run on; `None` for a local group or an
/// unknown id.
/// The claude session a saved tab is recreated with at startup, if any: one
/// whose session is not among the `live` ones (`new-session -A` ignores a
/// command for one that is). The same on either side: a remote tab's session
/// was found by its host's worker, and its directory is a path there.
pub fn resume_on_restore<'a>(
    claude: Option<&'a AgentSession>,
    uuid: &str,
    live: &[String],
) -> Option<&'a AgentSession> {
    claude.filter(|_| !live.iter().any(|live| live == uuid))
}

pub fn group_host(saved: &SavedState, group: usize) -> Option<&str> {
    saved
        .groups
        .iter()
        .find(|g| g.id == group)
        .and_then(|g| g.host.as_deref())
}

/// The startup reconciliation of the local bucket: [`reconcile`] over the
/// tabs of local groups only. Remote tabs are neither respawned locally nor
/// counted when deciding what to adopt — their host is reconciled on its own,
/// by [`reconcile_remote`], once it answers.
pub fn reconcile_local(saved: &SavedState, live: &[String], dead: &[DeadPane]) -> ReconcilePlan {
    let local = SavedState {
        tabs: saved
            .tabs
            .iter()
            .filter(|t| group_host(saved, t.group).is_none())
            .cloned()
            .collect(),
        ..saved.clone()
    };
    reconcile(&local, live, dead)
}

/// The tabs `kabelsalat resume` recreates right after boot: the local tabs
/// [`reconcile_local`] would respawn that carry a claude session. Plain
/// shells are left to the GUI — started at boot they would only lack the
/// desktop's environment — and a tab whose session is live is already
/// somebody's. Saved order, so the GUI attaches them in the order it shows.
pub fn boot_resume_plan(saved: &SavedState, live: &[String]) -> Vec<SavedTab> {
    reconcile_local(saved, live, &[])
        .respawn
        .into_iter()
        .filter(|tab| tab.claude.is_some())
        .collect()
}

/// The command a boot-time resume runs: the claude's [`AgentSession::resume_argv`]
/// behind a login shell. The user manager's environment has no `~/.cargo/bin`
/// and nothing from `.profile`; `$SHELL -l` brings that back without touching
/// any rc file. The words of `resume_argv` are a program name, a flag and a
/// session id — nothing a shell would reinterpret — so they are joined bare.
pub fn boot_resume_argv(shell: &str, session: &AgentSession) -> Vec<String> {
    vec![
        shell.to_string(),
        "-lc".into(),
        format!("exec {}", session.resume_argv().join(" ")),
    ]
}

/// Every remote host that has at least one saved tab, once, in group order:
/// the hosts to connect at startup. A host known only from its pending kills
/// is not connected unasked; its queue flushes on the next connect.
pub fn remote_hosts(saved: &SavedState) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for group in &saved.groups {
        let Some(host) = &group.host else { continue };
        if saved.tabs.iter().any(|t| t.group == group.id) && !hosts.contains(host) {
            hosts.push(host.clone());
        }
    }
    hosts
}

/// The saved group id whose Android pane comes back after a restart: the
/// group named by `android_owner`, as long as it still exists and is local
/// (the pane is a local widget). Pure.
pub fn android_restore_target(saved: &SavedState) -> Option<usize> {
    let owner = saved.android_owner.as_deref()?;
    saved
        .groups
        .iter()
        .find(|g| g.uuid == owner && g.host.is_none())
        .map(|g| g.id)
}

/// Which owner to persist: the group that holds a live Android, else the
/// group still queued for restore — restore is idle-driven, and a save in
/// that window must not forget it (same reasoning as `browser_open`). Pure.
pub fn android_owner_desired(live: Option<&str>, pending: Option<&str>) -> Option<String> {
    live.or(pending).map(str::to_string)
}

// ---- pane area ----------------------------------------------------------

/// A page of the global pane host: a running browser, by its uuid (a
/// directory under `browser-profiles/`), or the Android pane.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneKind {
    Browser(String),
    Android,
}

impl PaneKind {
    /// The GTK widget name a pane carries, so a tab-view page can be mapped
    /// back to its kind from its child widget: `pane-browser:<uuid>` or
    /// `pane-android`.
    pub fn widget_name(&self) -> String {
        match self {
            Self::Browser(uuid) => format!("pane-browser:{uuid}"),
            Self::Android => "pane-android".to_string(),
        }
    }

    /// Inverse of [`PaneKind::widget_name`]; `None` for any other name,
    /// `pane-browser:` without a uuid included. Pure.
    pub fn from_widget_name(name: &str) -> Option<Self> {
        match name.strip_prefix("pane-browser:") {
            Some("") => None,
            Some(uuid) => Some(Self::Browser(uuid.to_string())),
            None => (name == "pane-android").then_some(Self::Android),
        }
    }
}

// sdlint: implements PaneSelection
/// The page a group shows: its selection if open, else its home if open,
/// else the first page; `None` for an empty host. Pure.
pub fn resolve_selection(
    selected: Option<&PaneKind>,
    home: Option<&str>,
    pages: &[PaneKind],
) -> Option<PaneKind> {
    let home = home.map(|uuid| PaneKind::Browser(uuid.to_string()));
    selected
        .filter(|kind| pages.contains(kind))
        .cloned()
        .or(home.filter(|kind| pages.contains(kind)))
        .or_else(|| pages.first().cloned())
}

/// A group's selection after `opened` joined the host. The acting group of
/// an interactive open (`+`, Alt-2, Alt-3, a tab click) selects it. Every
/// other group, and any quiet open (CLI, restore, a restart after save or
/// reset), keeps its selection, or takes `opened` when it had none. Pure.
pub fn selection_after_open(
    selected: Option<PaneKind>,
    opened: &PaneKind,
    interactive: bool,
) -> Option<PaneKind> {
    match (interactive, selected) {
        (false, Some(kept)) => Some(kept),
        _ => Some(opened.clone()),
    }
}

/// A group's selection after `closed` left the host. A selection of
/// `closed` is dropped, unless the page comes back (its model still wants
/// to run: a save or reset restart). Pure.
pub fn selection_after_close(
    selected: Option<PaneKind>,
    closed: &PaneKind,
    coming_back: bool,
) -> Option<PaneKind> {
    selected.filter(|kind| coming_back || kind != closed)
}

/// What the active group's home browser is, for Alt-2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeFact {
    /// It has a handle, so a page.
    Page,
    /// It wants to run and has no handle: a save's or reset's restart.
    Restarting,
    /// Linked, with a model that does not want to run and is not doomed.
    Stopped,
    /// No home.
    None,
}

/// Whether a group's browser page is there or on its way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageFacts {
    /// The group's browser has a running Chromium, so a page.
    pub has_page: bool,
    /// Whether the linked browser wants to run; `None` without a link.
    pub linked_wants_running: Option<bool>,
    /// A spawn for the group waits for start-up maintenance.
    pub queued: bool,
}

impl PageFacts {
    /// A page is there or coming: it has one, its linked browser wants to
    /// run (starting, or restarting after a save or reset), or a spawn
    /// waits for start-up maintenance. Pure.
    pub fn coming(self) -> bool {
        self.has_page || self.linked_wants_running == Some(true) || self.queued
    }

    /// The home browser as Alt-2 sees it: a page, else a restart (wants to
    /// run), else stopped (linked), else none. Pure.
    pub fn home(self) -> HomeFact {
        match (self.has_page, self.linked_wants_running) {
            (true, _) => HomeFact::Page,
            (false, Some(true)) => HomeFact::Restarting,
            (false, Some(false)) => HomeFact::Stopped,
            (false, None) => HomeFact::None,
        }
    }
}

/// What Alt+2 looks at in the active group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserKeyFacts {
    /// The active group's home browser.
    pub home: HomeFact,
    /// A start for the group waits for start-up maintenance: its home's, or
    /// one of the page it selected (a queued "New browser…" or a stopped
    /// browser's Start), which the area shows as coming.
    pub queued: bool,
    pub panes_visible: bool,
    /// The global host has a page.
    pub has_panes: bool,
}

impl BrowserKeyFacts {
    /// The facts of a group whose home page is as `page` says;
    /// `selection_queued`: a queued start brings up the page it selected.
    pub fn new(
        page: PageFacts,
        selection_queued: bool,
        panes_visible: bool,
        has_panes: bool,
    ) -> Self {
        BrowserKeyFacts {
            home: page.home(),
            queued: page.queued || selection_queued,
            panes_visible,
            has_panes,
        }
    }
}

/// What Alt+2 does to the active group's pane area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserKeyStep {
    /// Hide the area (cancelling a queued start); every page keeps running.
    Hide,
    /// The home has a page: select it, area visible.
    Select,
    /// The home restarts by itself (a save or reset): select it and mark the
    /// area visible, so its page comes back shown. No start.
    Show,
    /// The home is stopped: select it, area visible, `Event::Start`.
    Start,
    /// No home: choose one (`home_choice`, adopt or create), select it,
    /// area visible.
    Create,
}

/// Alt+2 toggles the pane area as a whole: a visible area that shows
/// something (a page, or a start queued behind start-up maintenance, which
/// hiding cancels) hides, whichever page is selected. Otherwise the area
/// shows with the home browser selected, whatever was selected before, and
/// the step says what the home needs: nothing (`Select`), its restart
/// (`Show`), a start (`Start`) or to be chosen (`Create`) — also on an area
/// marked visible with nothing in it, which the user cannot see to hide.
/// Pure.
pub fn browser_key_step(facts: BrowserKeyFacts) -> BrowserKeyStep {
    match (
        facts.panes_visible && (facts.has_panes || facts.queued),
        facts.home,
    ) {
        (true, _) => BrowserKeyStep::Hide,
        (false, HomeFact::Page) => BrowserKeyStep::Select,
        (false, HomeFact::Restarting) => BrowserKeyStep::Show,
        (false, HomeFact::Stopped) => BrowserKeyStep::Start,
        (false, HomeFact::None) => BrowserKeyStep::Create,
    }
}

/// What the split does with the global pane host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStep {
    /// Make the host the split's end child.
    Attach,
    /// Take it out of the split; its pages keep running, unmapped.
    Detach,
    /// Leave it as it is.
    Keep,
}

/// Whether the host is to be the split's end child: exactly while the host
/// has a page and the active group's area (`active_visible`, `None` without
/// an active group) is visible; `attached` is how it is now. Pure.
pub fn host_step(attached: bool, has_page: bool, active_visible: Option<bool>) -> HostStep {
    let want = has_page && active_visible == Some(true);
    match (attached, want) {
        (false, true) => HostStep::Attach,
        (true, false) => HostStep::Detach,
        (true, true) | (false, false) => HostStep::Keep,
    }
}

/// One step of the app's shutdown, which `App::shutdown` runs in the order
/// of [`shutdown_plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownStep {
    /// Read the live divider back and take the pane host out of the split.
    ReadSplit,
    /// Take every browser's endpoint out of the sessions, which outlive the
    /// app, while it is still known.
    UnsetEndpoints,
    /// Write once more the metas that could not be written.
    RetryMetas,
    /// End the ssh masters of remote groups.
    EndRemoteMasters,
    /// Write `state.json`.
    SaveState,
    /// Stop the browsers and remove the ephemeral and doomed ones
    /// (`exit_browsers`).
    ExitBrowsers,
    /// Take Android's endpoints out of the sessions and tear it down.
    StopAndroid,
}

/// The shutdown in order. The state file is written before any browser is
/// stopped, from the models as they are, so what wanted to run is restored;
/// the endpoints leave the sessions and a lost meta is written before the
/// stop. Ending the ssh masters is bound to no other step. Every step runs
/// once. Pure.
pub fn shutdown_plan() -> [ShutdownStep; 7] {
    [
        ShutdownStep::ReadSplit,
        ShutdownStep::UnsetEndpoints,
        ShutdownStep::RetryMetas,
        ShutdownStep::EndRemoteMasters,
        ShutdownStep::SaveState,
        ShutdownStep::ExitBrowsers,
        ShutdownStep::StopAndroid,
    ]
}

impl SavedState {
    /// The state with the one split of the window written as `browser_split`
    /// and into every group too, so a version that still reads a group's
    /// split keeps the width. Pure.
    pub fn with_split(mut self, split: f64) -> Self {
        self.browser_split = Some(split);
        for group in &mut self.groups {
            group.browser_split = split;
        }
        self
    }
}

/// The app's terminal/pane split at start-up: the saved global value, else
/// (a file from before the split was global) the split of the saved active
/// tab's group, else the default. Pure.
pub fn saved_split(saved: &SavedState) -> f64 {
    saved.browser_split.unwrap_or_else(|| {
        saved
            .active
            .as_deref()
            .and_then(|uuid| saved.tabs.iter().find(|t| t.uuid == uuid))
            .and_then(|tab| saved.groups.iter().find(|g| g.id == tab.group))
            .map_or(DEFAULT_BROWSER_SPLIT, |g| g.browser_split)
    })
}

/// What `SavedState::sidebar_width` is written as: the divider's position
/// while the sidebar is shown and laid out, else the width it had. Pure.
pub fn sidebar_width_to_save(visible: bool, position: i32, previous: Option<i32>) -> Option<i32> {
    if visible && position > 0 {
        Some(position)
    } else {
        previous
    }
}

/// Who asks to start one named, stopped browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartAsker {
    /// The `+` menu's Start: the person, in the active group.
    Menu,
    /// `kabelsalat browser <name>`: an agent, from outside.
    Cli,
}

/// What starting a named browser does in the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartPlan {
    /// Start it (`Event::Start`, or queued behind start-up maintenance).
    pub start: bool,
    /// Select it in the active group.
    pub select_in_active: bool,
    /// Show the active group's area.
    pub show_area: bool,
    /// Focus follows (`focus_panes_or_terminal`).
    pub focus: bool,
}

/// Who queued a browser start behind start-up maintenance, if not the
/// start-up restore itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueuedStart {
    /// Alt-2.
    Key,
    /// The `+` menu's Start of a stopped browser.
    Menu,
    /// `kabelsalat browser`.
    Cli,
}

/// Who a queued start is recorded as queued by, once `asker` queues it and
/// `existing` had already: the person's Start replaces the record, so focus
/// follows when it runs; a CLI start never overrides a start the person
/// asked for (Alt-2 or the menu), and is recorded only where nobody was.
/// Pure.
pub fn queued_by_after(asker: StartAsker, existing: Option<QueuedStart>) -> QueuedStart {
    match asker {
        StartAsker::Menu => QueuedStart::Menu,
        StartAsker::Cli => existing.unwrap_or(QueuedStart::Cli),
    }
}

/// The plan of a start of browser `stopped` or not, asked by `asker`. Only
/// a stopped browser is started. The menu's start shows it in the active
/// group and focuses it; the CLI's is quiet: it selects nothing, shows no
/// area and moves no focus (its home groups without a selection select the
/// page when it joins, `selection_after_open`). Pure.
pub fn start_plan(asker: StartAsker, stopped: bool) -> StartPlan {
    let interactive = match asker {
        StartAsker::Menu => true,
        StartAsker::Cli => false,
    };
    StartPlan {
        start: stopped,
        select_in_active: stopped && interactive,
        show_area: stopped && interactive,
        focus: stopped && interactive,
    }
}

/// Whether the acting group's area is visible after a quiet open (`kabelsalat
/// browser [-g G]`): an existing area keeps its state; a first page shows
/// only in the active group, as a CLI-opened browser always has.
/// `other_open` is "the host already has a page". Invariant: a quiet open
/// never hides the area, so `panes_visible` true always yields true. Pure.
pub fn quiet_open_visible(panes_visible: bool, group_active: bool, other_open: bool) -> bool {
    panes_visible || (group_active && !other_open)
}

// ---- shared browsers ----------------------------------------------------

/// The groups, by id, whose home is browser `uuid`: the ones whose
/// terminals get its CDP endpoint. `homes` pairs each group id with its
/// home. Pure.
pub fn home_groups(homes: &[(usize, Option<&str>)], uuid: &str) -> Vec<usize> {
    homes
        .iter()
        .filter(|(_, home)| *home == Some(uuid))
        .map(|(id, _)| *id)
        .collect()
}

// sdlint: implements EndpointFanOut
/// The groups, by id, whose terminals get browser `uuid`'s CDP endpoint:
/// its home groups that are local. A remote group may keep a local home
/// browser, but its sessions live on another host and never get
/// `KABELSALAT_CDP`. `homes` gives each group's id, home and whether it is
/// remote. Pure.
pub fn endpoint_groups(homes: &[(usize, Option<&str>, bool)], uuid: &str) -> Vec<usize> {
    homes
        .iter()
        .filter(|(_, home, remote)| *home == Some(uuid) && !remote)
        .map(|(id, _, _)| *id)
        .collect()
}

/// Whether a remaining group uses browser `uuid`: as its home or as its
/// selection. `groups` pairs each remaining group's home with its
/// selection. Pure.
pub fn in_use_elsewhere(uuid: &str, groups: &[(Option<&str>, Option<&PaneKind>)]) -> bool {
    groups.iter().any(|(home, selected)| {
        *home == Some(uuid)
            || selected.is_some_and(|kind| *kind == PaneKind::Browser(uuid.to_string()))
    })
}

/// What a prune tells the browsers: every browser whose origin is one of
/// the `pruned` group uuids, in the order of `origins` (`(uuid, origin)`),
/// with whether it is kept — `in_use_elsewhere` over the `remaining`
/// groups' homes and selections. A browser of another origin, even a pruned
/// group's adopted home, hears nothing: its origin is not gone. Pure.
pub fn origin_removals(
    pruned: &[&str],
    origins: &[(&str, Option<&str>)],
    remaining: &[(Option<&str>, Option<&PaneKind>)],
) -> Vec<(String, bool)> {
    origins
        .iter()
        .filter(|(_, origin)| origin.is_some_and(|origin| pruned.contains(&origin)))
        .map(|(uuid, _)| (uuid.to_string(), in_use_elsewhere(uuid, remaining)))
        .collect()
}

/// Whether a browser's restart slot, and the selections kept for its
/// restart, are given up: it no longer wants to run — it is gone, doomed,
/// or a save's or reset's restart failed and left it stopped — and has no
/// page in the host. Pure.
pub fn restart_given_up(wants_running: bool, page_open: bool) -> bool {
    !wants_running && !page_open
}

/// One browser start of the start-up restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreStart {
    /// Start this browser (by uuid); it has a model.
    Browser(String),
    /// Start this group's (by group uuid) home, choosing one if it has
    /// none or its home is gone.
    Home(String),
}

/// The browsers the start-up restore brings back, in order:
/// 1. each browser of `open_browsers` that has a model, in that order;
/// 2. then the home of each group with `browser_open` whose home is neither
///    listed in step 1 nor has a model — an ephemeral home, gone after the
///    exit, gets a new one through `home_choice`.
///
/// A file without `open_browsers` (written before browsers were shared)
/// restores the home of every group with `browser_open`, as before.
/// Duplicates are dropped, and so is the `Home` of a group whose home (with
/// a model) an earlier `Home` already starts: one browser starts once.
/// Ephemeral browsers other than homes are not recreated: their identity
/// ended with them. Pure.
pub fn restore_starts(saved: &SavedState, has_model: impl Fn(&str) -> bool) -> Vec<RestoreStart> {
    let mut starts: Vec<RestoreStart> = Vec::new();
    let mut push = |start: RestoreStart| {
        if !starts.contains(&start) {
            starts.push(start);
        }
    };
    // The homes with a model a `Home` already starts: a second group of the
    // same home must not start it again.
    let mut homes_started: Vec<&str> = Vec::new();
    let listed: Vec<&str> = saved
        .open_browsers
        .iter()
        .flatten()
        .map(String::as_str)
        .filter(|uuid| has_model(uuid))
        .collect();
    for uuid in &listed {
        push(RestoreStart::Browser(uuid.to_string()));
    }
    for group in saved.groups.iter().filter(|group| group.browser_open) {
        let covered = match (&saved.open_browsers, group.browser.as_deref()) {
            (None, _) | (Some(_), None) => false,
            (Some(_), Some(home)) => listed.contains(&home) || has_model(home),
        };
        if covered {
            continue;
        }
        let shared = group.browser.as_deref().filter(|home| has_model(home));
        if let Some(home) = shared {
            if homes_started.contains(&home) {
                continue;
            }
            homes_started.push(home);
        }
        push(RestoreStart::Home(group.uuid.clone()));
    }
    starts
}

/// The selection group `group` (of `saved`) starts with: what it had
/// selected at the save ([`SavedGroup::saved_selection`]) when that page
/// comes back — a browser `starts` brings up, by uuid or as the home (with a
/// model) of a `Home` start's group, or Android when `android_target` (see
/// [`android_restore_target`]) is this group — else `None`, which resolves
/// to the home as before. Never a reason to start anything. Pure.
pub fn restored_selection(
    saved: &SavedState,
    group: &SavedGroup,
    starts: &[RestoreStart],
    has_model: impl Fn(&str) -> bool,
    android_target: Option<usize>,
) -> Option<PaneKind> {
    let comes_back = |kind: &PaneKind| match kind {
        PaneKind::Android => android_target == Some(group.id),
        PaneKind::Browser(uuid) => starts.iter().any(|start| match start {
            RestoreStart::Browser(started) => started == uuid,
            RestoreStart::Home(home_group) => {
                has_model(uuid)
                    && saved
                        .groups
                        .iter()
                        .any(|g| g.uuid == *home_group && g.browser.as_deref() == Some(uuid))
            }
        }),
    };
    group.saved_selection().filter(comes_back)
}

/// The active group as the start-up restore sees it, after its saved
/// selection was restored ([`restored_selection`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoringGroup<'a> {
    pub id: usize,
    pub home: Option<&'a str>,
    pub selected: Option<&'a PaneKind>,
    /// [`SavedGroup::area_was_visible`].
    pub was_visible: bool,
    /// Its Android comes back ([`android_restore_target`]).
    pub android_comes: bool,
}

/// The start-up restore for the active group: the queue in the order it
/// runs, and whether the group's area shows. The start that brings up the
/// page the group shows comes first — its selection, else its home — then
/// those of its home, then the rest, each in queue order. The area shows
/// when it was visible at the save and the page it shows comes back: a
/// start serves its selection or home (`start_serves`), or its Android
/// comes back while Android is selected. Every other group's area comes
/// back hidden. Reorders, never adds a start. `start_home` is the home of
/// a `Home` start's group. Pure.
pub fn restore_for_active<'a>(
    pending: Vec<PendingStart>,
    start_home: impl Fn(&PendingStart) -> Option<&'a str>,
    active: Option<RestoringGroup>,
) -> (Vec<PendingStart>, bool) {
    let Some(group) = active else {
        return (pending, false);
    };
    let serves_home =
        |start: &PendingStart| start_serves(start, start_home(start), group.id, group.home, None);
    // The browser the group shows: its selection, else its home; none
    // while Android is selected.
    let shows = match group.selected {
        Some(PaneKind::Browser(uuid)) => Some(uuid.as_str()),
        Some(PaneKind::Android) => None,
        None => group.home,
    };
    let brings_shown = |start: &PendingStart| {
        let brought = match start {
            PendingStart::Home(_) => start_home(start),
            PendingStart::Browser(uuid) | PendingStart::New { uuid, .. } => Some(uuid.as_str()),
        };
        shows.is_some_and(|shows| brought == Some(shows))
            || (group.selected.is_none() && serves_home(start))
    };
    let mut pending = pending;
    pending.sort_by_key(|start| (!brings_shown(start), !serves_home(start)));
    let android_shown = group.selected == Some(&PaneKind::Android) && group.android_comes;
    let shown = group.was_visible && (android_shown || pending.iter().any(brings_shown));
    (pending, shown)
}

/// A browser start waiting for start-up maintenance: the start-up restore's
/// and those asked for before maintenance was done.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PendingStart {
    /// Group (by id) `id`'s home, through `start_home`.
    Home(usize),
    /// This browser (by uuid), which has a model.
    Browser(String),
    /// The `+` menu's "New browser…": a new ephemeral browser, its uuid
    /// chosen when it was asked for (the asking group selects it at once),
    /// named `name`, with the group of uuid `origin` as its origin. It has
    /// no model until its turn comes.
    New {
        uuid: String,
        name: String,
        origin: String,
    },
}

/// Whether a prune cancels queued start `start`: a pruned group's home
/// (`dropped`, by id: ids are reused), or a new browser whose origin is a
/// `pruned` group (by uuid) and that no `remaining` group (home, selection)
/// has selected: like a browser of a pruned origin that no one uses, it
/// would otherwise come up shown by no group. A new browser is no group's
/// home, so only the selections count. Pure.
pub fn cancelled_by_prune(
    start: &PendingStart,
    dropped: &[usize],
    pruned: &[&str],
    remaining: &[(Option<&str>, Option<&PaneKind>)],
) -> bool {
    match start {
        PendingStart::Home(id) => dropped.contains(id),
        PendingStart::Browser(_) => false,
        PendingStart::New { uuid, origin, .. } => {
            let kind = PaneKind::Browser(uuid.clone());
            pruned.contains(&origin.as_str())
                && !remaining
                    .iter()
                    .any(|(_, selected)| *selected == Some(&kind))
        }
    }
}

/// The names the queued new browsers (`PendingStart::New`) will have, in
/// queue order: taken like the names of existing browsers. Pure.
pub fn queued_names(pending: &[PendingStart]) -> Vec<&str> {
    pending
        .iter()
        .filter_map(|start| match start {
            PendingStart::New { name, .. } => Some(name.as_str()),
            PendingStart::Home(_) | PendingStart::Browser(_) => None,
        })
        .collect()
}

/// Whether `start` brings up the page group `id` waits for: its own home
/// start, another group's home start of the same `home` (`start_home`: the
/// home of the group a `Home` start is for), or a start of its `home` or of
/// the browser it has `selected`. Pure.
pub fn start_serves(
    start: &PendingStart,
    start_home: Option<&str>,
    id: usize,
    home: Option<&str>,
    selected: Option<&PaneKind>,
) -> bool {
    match start {
        PendingStart::Home(group) => {
            *group == id || start_home.is_some_and(|start_home| home == Some(start_home))
        }
        PendingStart::Browser(uuid) => {
            home == Some(uuid.as_str())
                || selected.is_some_and(|kind| *kind == PaneKind::Browser(uuid.clone()))
        }
        // A new browser is nobody's home: only the group that asked for it
        // has it selected.
        PendingStart::New { uuid, .. } => {
            selected.is_some_and(|kind| *kind == PaneKind::Browser(uuid.clone()))
        }
    }
}

/// `SavedState.open_browsers`: the browsers that want to run, in tab-strip
/// order — `strip` (the host's browser pages in order) with each browser
/// restarting from a save or reset put back at its restart slot (`slots`),
/// those that do not `wanting` to run dropped — then the browsers of queued
/// starts not yet there, in queue order: a `Browser` start's, and a `Home`
/// start's group's home (`home_of`), if it has one; never a queued new
/// browser's. Pure.
pub fn open_browsers(
    strip: &[String],
    slots: &[(String, u32)],
    pending: &[PendingStart],
    home_of: impl Fn(usize) -> Option<String>,
    wanting: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut order: Vec<&str> = strip.iter().map(String::as_str).collect();
    let mut slots: Vec<(&str, u32)> = slots
        .iter()
        .map(|(uuid, slot)| (uuid.as_str(), *slot))
        .collect();
    // Lowest slot first, so each later one lands where it was.
    slots.sort_by_key(|(_, slot)| *slot);
    for (uuid, slot) in slots {
        if !order.contains(&uuid) {
            let at = usize::try_from(slot).unwrap_or(usize::MAX).min(order.len());
            order.insert(at, uuid);
        }
    }
    let mut open: Vec<String> = order
        .into_iter()
        .filter(|uuid| wanting(uuid))
        .map(str::to_string)
        .collect();
    for start in pending {
        let queued = match start {
            PendingStart::Browser(uuid) => Some(uuid.clone()),
            PendingStart::Home(id) => home_of(*id),
            // No meta yet, and a restore never recreates a non-home
            // ephemeral browser.
            PendingStart::New { .. } => None,
        };
        if let Some(uuid) = queued
            && !open.contains(&uuid)
        {
            open.push(uuid);
        }
    }
    open
}

/// The pixels of a group's origin dot: a `size`×`size` filled circle in
/// `rgb`, straight (not premultiplied) RGBA, rows top to bottom, its edge
/// anti-aliased and everything outside transparent. Pure.
pub fn dot_rgba(rgb: [u8; 3], size: u32) -> Vec<u8> {
    let radius = f64::from(size) / 2.0;
    let mut pixels = Vec::with_capacity((size as usize).pow(2) * 4);
    for y in 0..size {
        for x in 0..size {
            let dx = f64::from(x) + 0.5 - radius;
            let dy = f64::from(y) + 0.5 - radius;
            // The share of the pixel inside the circle, by its distance to
            // the edge.
            let coverage = (radius - dx.hypot(dy) + 0.5).clamp(0.0, 1.0);
            pixels.extend_from_slice(&rgb);
            pixels.push((coverage * 255.0).round() as u8);
        }
    }
    pixels
}

/// A successful `list-sessions` from a remote host, as plain data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteListing {
    /// Tab uuids of the live `ks-<uuid>` sessions.
    pub live: Vec<String>,
    /// The subset whose pane has died, with the exit code.
    pub dead: Vec<DeadPane>,
}

/// A remote tab whose session is live: attach, crashed if its pane died.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAttach {
    pub uuid: String,
    pub dead_exit: Option<i32>,
}

/// What to do with one host's tabs, as plain data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemotePlan {
    /// Tabs with a live session, in `tabs` order.
    pub attach: Vec<RemoteAttach>,
    /// Tabs without one: `new-session -A` creates a fresh session.
    pub respawn: Vec<String>,
    /// Tabs that must stay unspawned: there is no successful listing.
    pub wait: Vec<String>,
    /// Queued kills whose session still lives.
    pub kill: Vec<String>,
}

/// Plan one remote host's tabs. `listing` is `None` until the host answered
/// `list-sessions` successfully — and then every tab waits: an unreachable
/// host, a failed login or a refused host never produces a fresh shell.
/// Live `ks-*` sessions no tab claims are ignored, never adopted; they may
/// belong to another installation sharing the host's server.
pub fn reconcile_remote(
    tabs: &[String],
    listing: Option<&RemoteListing>,
    pending_kills: &[String],
) -> RemotePlan {
    let Some(listing) = listing else {
        return RemotePlan {
            wait: tabs.to_vec(),
            ..RemotePlan::default()
        };
    };
    let dead_exit = |uuid: &str| {
        listing
            .dead
            .iter()
            .find(|d| d.uuid == uuid)
            .map(|d| d.exit_code)
    };
    let mut plan = RemotePlan::default();
    for uuid in tabs {
        if listing.live.contains(uuid) {
            plan.attach.push(RemoteAttach {
                uuid: uuid.clone(),
                dead_exit: dead_exit(uuid),
            });
        } else {
            plan.respawn.push(uuid.clone());
        }
    }
    plan.kill = pending_kills
        .iter()
        .filter(|uuid| listing.live.contains(uuid) && !tabs.contains(uuid))
        .cloned()
        .collect();
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> SavedState {
        SavedState {
            groups: vec![
                SavedGroup {
                    uuid: "g-aaa".into(),
                    id: 0,
                    name: String::new(),
                    palette: 0,
                    browser_open: false,
                    browser_split: DEFAULT_BROWSER_SPLIT,
                    default_url: None,
                    host: None,
                    overview_root: None,
                    overview_mode: false,
                    android_front: false,
                    selected: None,
                    area_visible: None,
                    browser: None,
                },
                SavedGroup {
                    uuid: "g-bbb".into(),
                    id: 1,
                    name: "work".into(),
                    palette: 2,
                    browser_open: true,
                    browser_split: 640.0,
                    default_url: Some("http://localhost:3000".into()),
                    host: None,
                    overview_root: None,
                    overview_mode: false,
                    android_front: false,
                    selected: Some(PaneKind::Android),
                    area_visible: None,
                    browser: None,
                },
            ],
            tabs: vec![
                SavedTab {
                    uuid: "aaa".into(),
                    group: 0,
                    title: "bash".into(),
                    last_activity: Some(1_700_000_000),
                    last_title: Some("bash".into()),
                    claude: None,
                },
                SavedTab {
                    uuid: "bbb".into(),
                    group: 1,
                    title: "vim".into(),
                    last_activity: Some(1_700_000_500),
                    last_title: Some("vim".into()),
                    claude: None,
                },
                SavedTab {
                    uuid: "ccc".into(),
                    group: 1,
                    title: "logs".into(),
                    last_activity: None,
                    last_title: None,
                    claude: None,
                },
            ],
            active: Some("bbb".into()),
            sidebar_visible: false,
            linger_warning_dismissed: true,
            sidebar_order: SidebarOrder::default(),
            pending_kills: Vec::new(),
            android_owner: Some("g-bbb".into()),
            browser_split: None,
            open_browsers: None,
            sidebar_width: Some(310),
        }
    }

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kabelsalat-state-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roundtrip_via_json() {
        let state = sample_state();
        let json = serde_json::to_string(&state).unwrap();
        let back: SavedState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state);
    }

    #[test]
    fn legacy_state_without_group_uuids_gets_fresh_unique_ones() {
        // Written before SavedGroup carried a uuid: must still load, and every
        // group must come out with a non-empty, unique uuid.
        let json = r#"{
            "groups": [
                {"id": 0, "name": "", "palette": 0},
                {"id": 1, "name": "work", "palette": 2, "browser_open": true},
                {"id": 2, "name": "play", "palette": 3}
            ],
            "tabs": [],
            "active": null,
            "sidebar_visible": true
        }"#;
        let dir = tmp_dir("legacy-group-uuid");
        let path = dir.join("state.json");
        fs::write(&path, json).unwrap();

        let state = load(&path);
        assert_eq!(state.groups.len(), 3);
        let uuids: Vec<&str> = state.groups.iter().map(|g| g.uuid.as_str()).collect();
        assert!(uuids.iter().all(|u| !u.is_empty()));
        let mut sorted = uuids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 3, "group uuids must be unique: {uuids:?}");
        // Non-uuid fields survive untouched.
        assert_eq!(state.groups[1].name, "work");
        assert!(state.groups[1].browser_open);
        assert_eq!(state.groups[0].browser_split, DEFAULT_BROWSER_SPLIT);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_detailed_reports_a_backfill() {
        let json = r#"{
            "groups": [{"id": 0, "name": "", "palette": 0}],
            "tabs": [], "active": null, "sidebar_visible": true
        }"#;
        let dir = tmp_dir("load-detailed-backfill");
        let path = dir.join("state.json");
        fs::write(&path, json).unwrap();

        let outcome = load_detailed(&path);
        assert!(outcome.uuids_backfilled);
        assert!(!outcome.state.groups[0].uuid.is_empty());

        // Writing the backfilled state back makes the next load clean.
        save(&outcome.state, &path).unwrap();
        let again = load_detailed(&path);
        assert!(!again.uuids_backfilled);
        assert_eq!(again.state, outcome.state);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_detailed_reports_no_backfill_for_missing_or_corrupt_files() {
        let dir = tmp_dir("load-detailed-nofile");
        // Missing: nothing was minted, so nothing needs persisting.
        assert!(!load_detailed(&dir.join("state.json")).uuids_backfilled);
        // Corrupt: the default state has no groups, so likewise.
        let path = dir.join("bad.json");
        fs::write(&path, b"{ nope").unwrap();
        let outcome = load_detailed(&path);
        assert!(!outcome.uuids_backfilled);
        assert_eq!(outcome.state, SavedState::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_group_uuids_is_idempotent_and_reports_it() {
        let mut state = sample_state();
        assert!(!state.ensure_group_uuids(), "already-valid uuids stay put");
        state.groups[1].uuid = state.groups[0].uuid.clone();
        assert!(state.ensure_group_uuids(), "a duplicate is a backfill");
        assert!(!state.ensure_group_uuids());
    }

    #[test]
    fn group_uuids_survive_save_load_roundtrip() {
        let dir = tmp_dir("group-uuid-roundtrip");
        let path = dir.join("state.json");
        let state = sample_state();
        save(&state, &path).unwrap();

        let back = load(&path);
        assert_eq!(back, state);
        let uuids: Vec<&str> = back.groups.iter().map(|g| g.uuid.as_str()).collect();
        assert_eq!(uuids, ["g-aaa", "g-bbb"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_group_uuids_are_regenerated_on_load() {
        // Only reachable through a hand-edited or merged file, but a duplicate
        // would make two groups share one browser profile directory.
        let mut state = SavedState {
            groups: vec![
                SavedGroup::new(0, String::new(), 0),
                SavedGroup::new(1, "work".into(), 1),
            ],
            ..SavedState::default()
        };
        state.groups[1].uuid = state.groups[0].uuid.clone();
        state.ensure_group_uuids();
        assert_ne!(state.groups[0].uuid, state.groups[1].uuid);
        assert!(!state.groups[1].uuid.is_empty());
    }

    #[test]
    fn new_uuid_is_unique_and_well_formed() {
        let a = new_uuid();
        let b = new_uuid();
        assert_ne!(a, b);
        for u in [&a, &b] {
            assert_eq!(u.len(), 36, "{u}");
            let parts: Vec<&str> = u.split('-').collect();
            assert_eq!(
                parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
                vec![8, 4, 4, 4, 12],
                "{u}"
            );
            assert!(u.chars().all(|c| c.is_ascii_hexdigit() || c == '-'), "{u}");
        }
    }

    #[test]
    fn saved_group_new_generates_a_uuid() {
        let g = SavedGroup::new(7, "x".into(), 3);
        assert!(!g.uuid.is_empty());
        assert_eq!(g.id, 7);
        assert_eq!(g.palette, 3);
        assert!(!g.browser_open);
        assert_eq!(g.browser_split, DEFAULT_BROWSER_SPLIT);
        assert_eq!(g.default_url, None);
    }

    #[test]
    fn old_state_without_linger_flag_defaults_to_not_dismissed() {
        // A state file written before the linger flag existed must still load,
        // with the warning not dismissed.
        let json = r#"{
            "groups": [],
            "tabs": [],
            "active": null,
            "sidebar_visible": true
        }"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert!(!state.linger_warning_dismissed);
        assert_eq!(state, SavedState::default());
    }

    #[test]
    fn linger_flag_round_trips() {
        let mut state = sample_state();
        state.linger_warning_dismissed = true;
        let json = serde_json::to_string(&state).unwrap();
        let back: SavedState = serde_json::from_str(&json).unwrap();
        assert!(back.linger_warning_dismissed);
        assert_eq!(back, state);
    }

    #[test]
    fn old_group_without_browser_fields_loads() {
        // A state.json written before the browser pane existed.
        let json = r#"{
            "groups": [{ "id": 3, "name": "work", "palette": 1 }],
            "tabs": [],
            "active": null,
            "sidebar_visible": true
        }"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert_eq!(state.groups.len(), 1);
        assert_eq!(state.groups[0].id, 3);
        assert_eq!(state.groups[0].name, "work");
        assert_eq!(state.groups[0].palette, 1);
        assert!(!state.groups[0].browser_open);
        assert_eq!(state.groups[0].browser_split, DEFAULT_BROWSER_SPLIT);
    }

    #[test]
    fn old_group_without_default_url_loads() {
        // A state.json written before the per-group default URL existed. The
        // absent field is the whole migration: it loads as "no default URL".
        let json = r#"{
            "groups": [{
                "id": 3,
                "name": "work",
                "palette": 1,
                "browser_open": true,
                "browser_split": 640.0
            }],
            "tabs": [],
            "active": null,
            "sidebar_visible": true
        }"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert_eq!(state.groups.len(), 1);
        assert_eq!(state.groups[0].default_url, None);
        assert!(state.groups[0].browser_open);
        assert_eq!(state.groups[0].browser_split, 640.0);
    }

    #[test]
    fn default_url_round_trips() {
        let mut group = SavedGroup::new(4, "dev".into(), 0);
        group.default_url = Some("http://localhost:3000".into());
        let json = serde_json::to_string(&group).unwrap();
        let back: SavedGroup = serde_json::from_str(&json).unwrap();
        assert_eq!(back.default_url.as_deref(), Some("http://localhost:3000"));
        assert_eq!(back, group);
    }

    #[test]
    fn browser_fields_round_trip() {
        let state = sample_state();
        let json = serde_json::to_string(&state).unwrap();
        let back: SavedState = serde_json::from_str(&json).unwrap();
        assert!(!back.groups[0].browser_open);
        assert!(back.groups[1].browser_open);
        assert_eq!(back.groups[1].browser_split, 640.0);
        assert_eq!(back, state);
    }

    #[test]
    fn browser_fields_survive_save_and_load() {
        let dir = tmp_dir("browserfields");
        let path = dir.join("state.json");
        let state = sample_state();
        save(&state, &path).unwrap();
        let back = load(&path);
        assert!(back.groups[1].browser_open);
        assert_eq!(back.groups[1].browser_split, 640.0);
        let _ = fs::remove_dir_all(&dir);
    }

    // sdlint: proves StateFile "the state file is written atomically and a corrupt or missing one loads as defaults, which costs no browser"
    #[test]
    fn save_then_load_roundtrip() {
        let dir = tmp_dir("roundtrip");
        let path = dir.join("state.json");
        let state = sample_state();
        save(&state, &path).unwrap();
        assert_eq!(load(&path), state);
        // No temp file left behind.
        assert!(!dir.join(".state.json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_creates_missing_directories() {
        let dir = tmp_dir("mkdirs");
        let path = dir.join("nested/deeper/state.json");
        save(&sample_state(), &path).unwrap();
        assert_eq!(load(&path), sample_state());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_file_yields_default() {
        let dir = tmp_dir("missing");
        let state = load(&dir.join("state.json"));
        assert_eq!(state, SavedState::default());
        assert!(state.sidebar_visible);
        let _ = fs::remove_dir_all(&dir);
    }

    // sdlint: proves StateFile "the state file is written atomically and a corrupt or missing one loads as defaults, which costs no browser"
    #[test]
    fn load_corrupt_file_renames_aside_and_yields_default() {
        let dir = tmp_dir("corrupt");
        let path = dir.join("state.json");
        fs::write(&path, b"{ this is not json").unwrap();
        assert_eq!(load(&path), SavedState::default());
        // The corrupt file was moved aside, not deleted.
        assert!(!path.exists());
        let aside = dir.join("state.json.corrupt");
        assert_eq!(fs::read(&aside).unwrap(), b"{ this is not json");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_empty_everything() {
        let plan = reconcile(&SavedState::default(), &[], &[]);
        assert_eq!(plan, ReconcilePlan::default());
    }

    #[test]
    fn reconcile_all_live_attaches_in_saved_order() {
        let state = sample_state();
        let live = vec!["ccc".to_string(), "aaa".to_string(), "bbb".to_string()];
        let plan = reconcile(&state, &live, &[]);
        let uuids: Vec<_> = plan.attach.iter().map(|a| a.tab.uuid.as_str()).collect();
        assert_eq!(uuids, ["aaa", "bbb", "ccc"]);
        assert!(plan.attach.iter().all(|a| a.dead_exit.is_none()));
        assert!(plan.respawn.is_empty());
        assert!(plan.adopt.is_empty());
    }

    #[test]
    fn reconcile_no_live_sessions_respawns_all() {
        let state = sample_state();
        let plan = reconcile(&state, &[], &[]);
        assert!(plan.attach.is_empty());
        assert_eq!(plan.respawn, state.tabs);
        assert!(plan.adopt.is_empty());
    }

    #[test]
    fn reconcile_mixed_live_and_gone() {
        let state = sample_state();
        let live = vec!["bbb".to_string()];
        let plan = reconcile(&state, &live, &[]);
        assert_eq!(plan.attach.len(), 1);
        assert_eq!(plan.attach[0].tab.uuid, "bbb");
        let respawned: Vec<_> = plan.respawn.iter().map(|t| t.uuid.as_str()).collect();
        assert_eq!(respawned, ["aaa", "ccc"]);
        assert!(plan.adopt.is_empty());
    }

    #[test]
    fn reconcile_adopts_orphans_in_live_order() {
        let state = sample_state();
        let live = vec!["zzz".to_string(), "aaa".to_string(), "yyy".to_string()];
        let plan = reconcile(&state, &live, &[]);
        let adopted: Vec<_> = plan.adopt.iter().map(|o| o.uuid.as_str()).collect();
        assert_eq!(adopted, ["zzz", "yyy"]);
        assert_eq!(plan.attach.len(), 1);
        assert_eq!(plan.respawn.len(), 2);
    }

    #[test]
    fn reconcile_marks_dead_panes_on_attach_and_orphan() {
        let state = sample_state();
        let live = vec!["aaa".to_string(), "bbb".to_string(), "zzz".to_string()];
        let dead = vec![
            DeadPane {
                uuid: "bbb".into(),
                exit_code: 3,
            },
            DeadPane {
                uuid: "zzz".into(),
                exit_code: 127,
            },
        ];
        let plan = reconcile(&state, &live, &dead);
        assert_eq!(plan.attach[0].dead_exit, None); // aaa alive
        assert_eq!(plan.attach[1].dead_exit, Some(3)); // bbb crashed
        assert_eq!(plan.adopt[0].dead_exit, Some(127)); // orphan crashed
    }

    // --- tab age fields ---

    #[test]
    fn tab_age_fields_round_trip() {
        let tab = SavedTab {
            uuid: "aaa".into(),
            group: 0,
            title: "claude".into(),
            last_activity: Some(1_755_000_000),
            last_title: Some("claude — writing tests".into()),
            claude: None,
        };
        let json = serde_json::to_string(&tab).unwrap();
        let back: SavedTab = serde_json::from_str(&json).unwrap();
        assert_eq!(back.last_activity, Some(1_755_000_000));
        assert_eq!(back.last_title.as_deref(), Some("claude — writing tests"));
        assert_eq!(back, tab);
    }

    #[test]
    fn old_tab_without_age_fields_loads_as_none() {
        // A state.json written before tab ages existed. Absent fields are the
        // whole migration: the app seeds such tabs with "now", once.
        let json = r#"{
            "groups": [],
            "tabs": [{ "uuid": "aaa", "group": 0, "title": "bash" }],
            "active": null,
            "sidebar_visible": true
        }"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert_eq!(state.tabs.len(), 1);
        assert_eq!(state.tabs[0].title, "bash");
        assert_eq!(state.tabs[0].last_activity, None);
        assert_eq!(state.tabs[0].last_title, None);
    }

    #[test]
    fn reconcile_carries_age_fields_through_attach_and_respawn() {
        // Neither path may silently reset a tab's age: an attached tab keeps the
        // persisted stamp, and a respawned one keeps it too — the shell is new,
        // but "when did the user last do something here" is unchanged by the
        // fact that we had to recreate the session.
        let state = sample_state();
        let plan = reconcile(&state, &["aaa".to_string()], &[]);
        assert_eq!(plan.attach[0].tab.last_activity, Some(1_700_000_000));
        assert_eq!(plan.attach[0].tab.last_title.as_deref(), Some("bash"));
        assert_eq!(plan.respawn[0].last_activity, Some(1_700_000_500));
        assert_eq!(plan.respawn[0].last_title.as_deref(), Some("vim"));
        assert_eq!(plan.respawn[1].last_activity, None);
        assert_eq!(plan.respawn[1].last_title, None);
    }

    // --- claude sessions ---

    #[test]
    fn codex_session_resumes_with_the_codex_subcommand_and_round_trips() {
        let session = AgentSession::codex(
            "0199a213-81c0-7800-8aa1-bbab2a035a53".into(),
            PathBuf::from("/home/me/project"),
        );
        assert_eq!(
            session.resume_argv(),
            ["codex", "resume", "0199a213-81c0-7800-8aa1-bbab2a035a53"]
        );
        let json = serde_json::to_string(&session).unwrap();
        assert!(json.contains(r#""kind":"codex""#));
        assert_eq!(
            serde_json::from_str::<AgentSession>(&json).unwrap(),
            session
        );
    }

    #[test]
    fn agent_kinds_are_named_after_their_program() {
        assert_eq!(AgentKind::Claude.name(), "claude");
        assert_eq!(AgentKind::Codex.name(), "codex");
    }

    #[test]
    fn a_claude_session_keeps_its_old_on_disk_shape() {
        // No "kind" key is written for claude, and one-less files load as claude.
        let session = AgentSession::claude("abc".into(), PathBuf::from("/p"));
        let json = serde_json::to_string(&session).unwrap();
        assert!(!json.contains("kind"));
        let old: AgentSession = serde_json::from_str(r#"{"id":"abc","cwd":"/p"}"#).unwrap();
        assert_eq!(old, session);
        assert_eq!(old.kind, AgentKind::Claude);
    }

    #[test]
    fn boot_resume_runs_codex_through_a_login_shell_too() {
        let session = AgentSession::codex("abc-123".into(), PathBuf::from("/p"));
        assert_eq!(
            boot_resume_argv("/bin/zsh", &session)[2],
            "exec codex resume abc-123"
        );
    }

    #[test]
    fn claude_session_round_trips_and_builds_the_resume_command() {
        let tab = SavedTab {
            uuid: "aaa".into(),
            group: 0,
            title: "claude".into(),
            last_activity: None,
            last_title: None,
            claude: Some(AgentSession::claude(
                "7b776c86-7bbd-5685-bafa-ec6d54623792".into(),
                PathBuf::from("/home/me/project"),
            )),
        };
        let json = serde_json::to_string(&tab).unwrap();
        let back: SavedTab = serde_json::from_str(&json).unwrap();
        assert_eq!(back, tab);
        assert_eq!(
            back.claude.unwrap().resume_argv(),
            ["claude", "--resume", "7b776c86-7bbd-5685-bafa-ec6d54623792"]
        );
    }

    #[test]
    fn old_tab_without_claude_field_loads_as_none() {
        let json = r#"{
            "groups": [],
            "tabs": [{ "uuid": "aaa", "group": 0, "title": "bash" }],
            "active": null,
            "sidebar_visible": true
        }"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert_eq!(state.tabs[0].claude, None);
    }

    #[test]
    fn reconcile_carries_the_claude_session_into_respawn() {
        // The whole point of the field: a tab whose session did not survive
        // still knows which claude to bring back.
        let mut state = sample_state();
        let session = AgentSession::claude("sid".into(), PathBuf::from("/work"));
        state.tabs[1].claude = Some(session.clone());
        let plan = reconcile(&state, &["aaa".to_string()], &[]);
        assert_eq!(plan.attach[0].tab.claude, None);
        assert_eq!(plan.respawn[0].claude, Some(session));
        assert_eq!(plan.respawn[1].claude, None);
    }

    #[test]
    fn resume_on_restore_for_a_gone_tab_with_a_session_on_either_side() {
        let mut state = remote_state(); // group 1 is remote
        let session = AgentSession::claude("sid".into(), PathBuf::from("/work"));
        state.tabs[0].claude = Some(session.clone()); // aaa: local
        state.tabs[1].claude = Some(session.clone()); // bbb: remote
        let gone: Vec<String> = Vec::new();
        let resume = |tab: &SavedTab, live: &[String]| {
            resume_on_restore(tab.claude.as_ref(), &tab.uuid, live).cloned()
        };
        // Session gone, claude known: resume.
        assert_eq!(resume(&state.tabs[0], &gone), Some(session.clone()));
        // Session survived: -A attaches, nothing to resume.
        assert_eq!(resume(&state.tabs[0], &["aaa".to_string()]), None);
        // A remote tab is the same decision, taken once its host has listed
        // its sessions: the worker found the claude there, and its directory
        // is a path on that host.
        assert_eq!(resume(&state.tabs[1], &gone), Some(session));
        assert_eq!(resume(&state.tabs[1], &["bbb".to_string()]), None);
        // Nothing known.
        assert_eq!(resume(&state.tabs[2], &gone), None);
    }

    #[test]
    fn newest_first_index_lands_before_the_groups_first_tab() {
        // Tabs of groups 0,1,1,2 already exist. A new group-1 tab goes in
        // front of the first group-1 tab; a new group-2 tab in front of the
        // only group-2 tab; a group with no tabs yet appends at the end.
        let groups = [0, 1, 1, 2];
        assert_eq!(newest_first_index(&groups, 1), 1);
        assert_eq!(newest_first_index(&groups, 2), 3);
        assert_eq!(newest_first_index(&groups, 0), 0);
        assert_eq!(newest_first_index(&groups, 7), 4);
        assert_eq!(newest_first_index(&[], 0), 0);
    }

    #[test]
    fn activity_order_is_youngest_first_and_stable() {
        assert_eq!(activity_order(&[3600, 0, 60]), vec![1, 2, 0]);
        // Equal ages keep their vec order.
        assert_eq!(activity_order(&[60, 0, 60, 0]), vec![1, 3, 0, 2]);
        assert_eq!(activity_order(&[]), Vec::<usize>::new());
    }

    #[test]
    fn activity_order_keeps_now_tabs_in_vec_order() {
        // Both read "now": the raw seconds must not reorder them, or two
        // busy tabs would swap on every chunk of output.
        assert_eq!(activity_order(&[40, 5]), vec![0, 1]);
        assert_eq!(activity_order(&[5, 40]), vec![0, 1]);
        assert_eq!(activity_order(&[59, 0, 30]), vec![0, 1, 2]);
    }

    #[test]
    fn activity_order_of_idle_tabs_does_not_flap_over_time() {
        // Tab 1 was active 30 s after tab 0. Re-sorted every 30 s with no
        // new activity, once tab 1 leads it must stay ahead, even as the
        // two cross minute boundaries at different moments.
        let mut younger_leads = false;
        for older in (30..=300).step_by(30) {
            let order = activity_order(&[older, older - 30]);
            if younger_leads {
                assert_eq!(order, vec![1, 0], "reverted at {older} s");
            }
            younger_leads = order == vec![1, 0];
        }
        assert!(younger_leads);
    }

    #[test]
    fn age_bucket_matches_the_label_granularity() {
        // Everything under a minute is one bucket, so two tabs that both
        // read "now" compare equal however their seconds differ.
        assert_eq!(age_bucket(0), 0);
        assert_eq!(age_bucket(59), 0);
        assert_eq!(age_bucket(60), 60);
        assert_eq!(age_bucket(119), 60);
        assert_eq!(age_bucket(120), 120);
        assert_eq!(age_bucket(3_599), 59 * 60);
        assert_eq!(age_bucket(3_600), 3_600);
        assert_eq!(age_bucket(7_199), 3_600);
        assert_eq!(age_bucket(86_399), 23 * 3_600);
        assert_eq!(age_bucket(86_400), 86_400);
        assert_eq!(age_bucket(40 * 86_400 + 5), 40 * 86_400);
        // Monotonic: never orders an older tab above a younger one.
        let samples = [0, 1, 59, 60, 61, 3_599, 3_600, 86_399, 86_400, 900_000];
        assert!(
            samples
                .windows(2)
                .all(|w| age_bucket(w[0]) <= age_bucket(w[1]))
        );
    }

    fn nav(tabs: &[usize]) -> NavGroup {
        NavGroup {
            tabs: tabs.to_vec(),
        }
    }

    #[test]
    fn nav_target_steps_inside_the_active_group() {
        let groups = [nav(&[1, 2, 3]), nav(&[4, 5])];
        assert_eq!(nav_target(&groups, 1, 1), Some(2));
        assert_eq!(nav_target(&groups, 2, 1), Some(3));
        assert_eq!(nav_target(&groups, 3, -1), Some(2));
    }

    #[test]
    fn nav_target_steps_into_the_neighbouring_group_at_its_near_end() {
        // The tabs form one list: past the end of a group comes the next
        // group's first tab, before its start the previous group's last.
        let groups = [nav(&[1, 2, 3]), nav(&[4, 5, 6])];
        assert_eq!(nav_target(&groups, 3, 1), Some(4));
        assert_eq!(nav_target(&groups, 4, -1), Some(3));
        // Wraps around at both ends.
        assert_eq!(nav_target(&groups, 6, 1), Some(1));
        assert_eq!(nav_target(&groups, 1, -1), Some(6));
    }

    #[test]
    fn nav_target_skips_empty_groups_and_wraps_a_lone_group() {
        let groups = [nav(&[]), nav(&[1, 2]), nav(&[]), nav(&[3])];
        assert_eq!(nav_target(&groups, 2, 1), Some(3));
        assert_eq!(nav_target(&groups, 1, -1), Some(3));
        assert_eq!(nav_target(&groups, 3, 1), Some(1));

        let lone = [nav(&[1, 2, 3])];
        assert_eq!(nav_target(&lone, 3, 1), Some(1));
        assert_eq!(nav_target(&lone, 1, -1), Some(3));
        assert_eq!(nav_target(&[nav(&[7])], 7, 1), Some(7));
    }

    #[test]
    fn nav_target_is_none_for_an_unknown_tab() {
        assert_eq!(nav_target(&[nav(&[1, 2])], 9, 1), None);
        assert_eq!(nav_target(&[], 1, 1), None);
    }

    #[test]
    fn sidebar_order_defaults_to_activity_and_round_trips() {
        let json = r#"{"groups": [], "tabs": [], "active": null, "sidebar_visible": true}"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert_eq!(state.sidebar_order, SidebarOrder::Activity);

        let manual = SavedState {
            sidebar_order: SidebarOrder::Manual,
            ..state
        };
        let json = serde_json::to_string(&manual).unwrap();
        assert!(json.contains(r#""sidebar_order":"manual""#));
        let back: SavedState = serde_json::from_str(&json).unwrap();
        assert_eq!(back.sidebar_order, SidebarOrder::Manual);
    }

    // --- remote groups ---

    #[test]
    fn old_group_without_host_loads_as_local() {
        let json = r#"{
            "groups": [{"id": 1, "name": "w", "palette": 0}],
            "tabs": [], "active": null, "sidebar_visible": true
        }"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert_eq!(state.groups[0].host, None);
        assert!(state.pending_kills.is_empty());
    }

    #[test]
    fn host_and_pending_kills_survive_save_and_load() {
        let dir = tmp_dir("remote-fields");
        let path = dir.join("state.json");
        let mut state = sample_state();
        state.groups[1].host = Some("me@build-box".into());
        state.pending_kills = vec![PendingKill {
            host: "me@build-box".into(),
            uuid: "dead-beef".into(),
        }];
        save(&state, &path).unwrap();
        let back = load(&path);
        assert_eq!(back.groups[1].host.as_deref(), Some("me@build-box"));
        assert_eq!(back.pending_kills, state.pending_kills);
        assert_eq!(back, state);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_group_new_is_local() {
        assert_eq!(SavedGroup::new(1, "x".into(), 0).host, None);
    }

    #[test]
    fn validate_host_accepts_ssh_destinations_verbatim() {
        for host in [
            "build-box",
            "me@build-box",
            "ssh://me@build-box:2222",
            "me@[::1]",
            "10.0.0.7",
        ] {
            assert_eq!(validate_host(host), Ok(()), "{host}");
        }
    }

    #[test]
    fn validate_host_rejects_empty_whitespace_control_and_dash() {
        assert_eq!(validate_host(""), Err(HostError::Empty));
        assert_eq!(validate_host("me@build box"), Err(HostError::BadCharacter));
        assert_eq!(validate_host(" build-box"), Err(HostError::BadCharacter));
        assert_eq!(validate_host("build-box\n"), Err(HostError::BadCharacter));
        assert_eq!(validate_host("build\u{7}box"), Err(HostError::BadCharacter));
        assert_eq!(
            validate_host("-oProxyCommand=evil"),
            Err(HostError::LeadingDash)
        );
    }

    #[test]
    fn host_errors_read_as_sentences() {
        assert!(HostError::LeadingDash.to_string().contains("'-'"));
        assert!(!HostError::Empty.to_string().is_empty());
    }

    #[test]
    fn drop_allowed_only_within_one_host() {
        assert!(drop_allowed(None, None));
        assert!(drop_allowed(Some("a"), Some("a")));
        assert!(!drop_allowed(None, Some("a")));
        assert!(!drop_allowed(Some("a"), None));
        // Destinations are compared verbatim: two spellings are two hosts.
        assert!(!drop_allowed(Some("a"), Some("me@a")));
    }

    // --- per-host restore ---

    fn remote_state() -> SavedState {
        let mut state = sample_state();
        // Group 1 ("work", tabs bbb and ccc) lives on a remote host.
        state.groups[1].host = Some("me@box".into());
        state
    }

    #[test]
    fn a_local_only_state_reconciles_exactly_as_before() {
        let state = sample_state();
        for live in [
            vec![],
            vec!["aaa".to_string()],
            vec!["zzz".to_string(), "bbb".to_string()],
        ] {
            let dead = vec![DeadPane {
                uuid: "bbb".into(),
                exit_code: 3,
            }];
            assert_eq!(
                reconcile_local(&state, &live, &dead),
                reconcile(&state, &live, &dead)
            );
        }
    }

    #[test]
    fn local_reconcile_never_respawns_remote_tabs_locally() {
        let plan = reconcile_local(&remote_state(), &[], &[]);
        let respawned: Vec<_> = plan.respawn.iter().map(|t| t.uuid.as_str()).collect();
        assert_eq!(respawned, ["aaa"]);
        assert!(plan.attach.is_empty());
        assert!(plan.adopt.is_empty());
    }

    #[test]
    fn local_reconcile_still_adopts_local_orphans() {
        let plan = reconcile_local(&remote_state(), &["zzz".to_string()], &[]);
        let adopted: Vec<_> = plan.adopt.iter().map(|o| o.uuid.as_str()).collect();
        assert_eq!(adopted, ["zzz"]);
    }

    #[test]
    fn group_host_names_the_host_or_none() {
        let state = remote_state();
        assert_eq!(group_host(&state, 0), None);
        assert_eq!(group_host(&state, 1), Some("me@box"));
        assert_eq!(group_host(&state, 99), None);
    }

    #[test]
    fn an_unreachable_host_never_respawns() {
        // No successful list-sessions: every tab waits, nothing is spawned,
        // attached or killed — whatever is queued.
        let tabs = vec!["x".to_string(), "y".to_string()];
        let plan = reconcile_remote(&tabs, None, &["k".to_string()]);
        assert!(plan.attach.is_empty());
        assert!(plan.respawn.is_empty());
        assert!(plan.kill.is_empty());
        assert_eq!(plan.wait, tabs);
    }

    #[test]
    fn a_listed_host_attaches_and_respawns_but_never_adopts() {
        let tabs = vec!["x".to_string(), "y".to_string()];
        let listing = RemoteListing {
            // "stranger" may belong to another installation: ignored.
            live: vec!["stranger".to_string(), "x".to_string()],
            dead: vec![DeadPane {
                uuid: "x".into(),
                exit_code: 3,
            }],
        };
        let plan = reconcile_remote(&tabs, Some(&listing), &[]);
        assert_eq!(
            plan.attach,
            vec![RemoteAttach {
                uuid: "x".into(),
                dead_exit: Some(3)
            }]
        );
        assert_eq!(plan.respawn, vec!["y".to_string()]);
        assert!(plan.wait.is_empty());
        assert!(plan.kill.is_empty());
    }

    #[test]
    fn pending_kills_flush_only_sessions_that_still_live() {
        let listing = RemoteListing {
            live: vec!["k1".to_string()],
            dead: Vec::new(),
        };
        let plan = reconcile_remote(&[], Some(&listing), &["k1".to_string(), "k2".to_string()]);
        assert_eq!(plan.kill, vec!["k1".to_string()]);
    }

    #[test]
    fn remote_hosts_lists_each_host_with_tabs_once_in_group_order() {
        let mut state = remote_state();
        let mut second = SavedGroup::new(2, "again".into(), 0);
        second.host = Some("me@box".into());
        let mut empty = SavedGroup::new(3, "idle".into(), 0);
        empty.host = Some("other".into());
        let mut third = SavedGroup::new(4, "b".into(), 0);
        third.host = Some("b-host".into());
        state.groups.extend([second, empty, third]);
        for (uuid, group) in [("d", 2), ("e", 4)] {
            state.tabs.push(SavedTab {
                uuid: uuid.into(),
                group,
                title: String::new(),
                last_activity: None,
                last_title: None,
                claude: None,
            });
        }
        assert_eq!(remote_hosts(&state), ["me@box", "b-host"]);
        assert!(remote_hosts(&sample_state()).is_empty());
    }

    // --- boot resume (kabelsalat resume) ---

    fn claude_tab(uuid: &str, group: usize) -> SavedTab {
        SavedTab {
            uuid: uuid.into(),
            group,
            title: "claude".into(),
            last_activity: None,
            last_title: None,
            claude: Some(AgentSession::claude(
                format!("sess-{uuid}"),
                PathBuf::from(format!("/home/me/{uuid}")),
            )),
        }
    }

    #[test]
    fn boot_plan_keeps_only_local_claude_tabs_whose_session_is_gone() {
        let mut state = sample_state();
        state.groups.push(SavedGroup {
            uuid: "g-remote".into(),
            id: 7,
            name: "box".into(),
            palette: 0,
            browser_open: false,
            browser_split: DEFAULT_BROWSER_SPLIT,
            default_url: None,
            host: Some("me@box".into()),
            overview_root: None,
            overview_mode: false,
            android_front: false,
            selected: None,
            area_visible: None,
            browser: None,
        });
        // aaa/bbb/ccc are plain shells. Add a resumable claude, a claude that
        // is still live, and a claude on a remote host.
        state.tabs.push(claude_tab("gone", 1));
        state.tabs.push(claude_tab("live", 1));
        state.tabs.push(claude_tab("far", 7));
        let plan = boot_resume_plan(&state, &["live".to_string(), "bbb".to_string()]);
        let uuids: Vec<&str> = plan.iter().map(|t| t.uuid.as_str()).collect();
        assert_eq!(uuids, vec!["gone"]);
    }

    #[test]
    fn boot_plan_is_empty_without_claude_tabs() {
        assert!(boot_resume_plan(&sample_state(), &[]).is_empty());
    }

    #[test]
    fn boot_plan_keeps_saved_order() {
        let mut state = sample_state();
        state.tabs.push(claude_tab("second", 1));
        state.tabs.insert(0, claude_tab("first", 0));
        let plan = boot_resume_plan(&state, &[]);
        let uuids: Vec<&str> = plan.iter().map(|t| t.uuid.as_str()).collect();
        assert_eq!(uuids, vec!["first", "second"]);
    }

    #[test]
    fn boot_resume_runs_through_a_login_shell() {
        // The user manager's environment has no ~/.cargo/bin and nothing from
        // .profile; a login shell brings that back without touching rc files.
        let session = AgentSession::claude("abc-123".into(), PathBuf::from("/home/me/proj"));
        assert_eq!(
            boot_resume_argv("/bin/zsh", &session),
            vec![
                "/bin/zsh".to_string(),
                "-lc".into(),
                "exec claude --resume abc-123".into()
            ]
        );
    }

    // --- android pane ---

    #[test]
    fn old_state_without_android_owner_loads_as_none() {
        let json = r#"{"groups": [], "tabs": [], "active": null, "sidebar_visible": true}"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert_eq!(state.android_owner, None);
    }

    #[test]
    fn android_owner_survives_save_and_load() {
        let dir = tmp_dir("androidowner");
        let path = dir.join("state.json");
        save(&sample_state(), &path).unwrap();
        assert_eq!(load(&path).android_owner.as_deref(), Some("g-bbb"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn android_restore_targets_the_owning_local_group() {
        // sample_state: g-bbb is group id 1, local.
        assert_eq!(android_restore_target(&sample_state()), Some(1));
    }

    #[test]
    fn android_restore_is_a_noop_without_a_usable_owner() {
        let mut state = sample_state();
        state.android_owner = None;
        assert_eq!(android_restore_target(&state), None);

        state.android_owner = Some("g-gone".into());
        assert_eq!(android_restore_target(&state), None);

        // A remote group cannot host the (local) pane.
        let mut remote = sample_state();
        remote.groups[1].host = Some("me@box".into());
        assert_eq!(android_restore_target(&remote), None);
    }

    #[test]
    fn the_desired_android_owner_keeps_a_pending_restore() {
        assert_eq!(
            android_owner_desired(Some("g-aaa"), None).as_deref(),
            Some("g-aaa")
        );
        // Restore is idle-driven: a save before it ran must not forget it.
        assert_eq!(
            android_owner_desired(None, Some("g-bbb")).as_deref(),
            Some("g-bbb")
        );
        assert_eq!(
            android_owner_desired(Some("g-aaa"), Some("g-bbb")).as_deref(),
            Some("g-aaa")
        );
        assert_eq!(android_owner_desired(None, None), None);
    }

    // --- pane area ---

    fn browser(uuid: &str) -> PaneKind {
        PaneKind::Browser(uuid.to_string())
    }

    #[test]
    fn pane_kinds_round_trip_through_their_widget_names() {
        assert_eq!(browser("b-1").widget_name(), "pane-browser:b-1");
        assert_eq!(PaneKind::Android.widget_name(), "pane-android");
        for kind in [browser("b-1"), browser("0f3e-42"), PaneKind::Android] {
            assert_eq!(PaneKind::from_widget_name(&kind.widget_name()), Some(kind));
        }
        assert_eq!(PaneKind::from_widget_name(""), None);
        assert_eq!(PaneKind::from_widget_name("KstWaylandPane"), None);
        assert_eq!(PaneKind::from_widget_name("pane-browser:"), None);
        assert_eq!(PaneKind::from_widget_name("pane-browser"), None);
        assert_eq!(PaneKind::from_widget_name("pane-android:x"), None);
    }

    // sdlint: proves PaneSelection "a group shows its selection while that page is open, else its home's page, else the first page"
    #[test]
    fn a_group_shows_its_open_selection_else_its_open_home_else_the_first_page() {
        let pages = [PaneKind::Android, browser("a"), browser("h")];
        // Selected and open.
        assert_eq!(
            resolve_selection(Some(&browser("a")), Some("h"), &pages),
            Some(browser("a"))
        );
        // Selection of Android.
        assert_eq!(
            resolve_selection(Some(&PaneKind::Android), Some("h"), &pages),
            Some(PaneKind::Android)
        );
        // Selected but closed: the home.
        assert_eq!(
            resolve_selection(Some(&browser("gone")), Some("h"), &pages),
            Some(browser("h"))
        );
        assert_eq!(
            resolve_selection(None, Some("h"), &pages),
            Some(browser("h"))
        );
        // No home, or a home without a page: the first page.
        assert_eq!(
            resolve_selection(Some(&browser("gone")), None, &pages),
            Some(PaneKind::Android)
        );
        assert_eq!(
            resolve_selection(None, Some("stopped"), &pages),
            Some(PaneKind::Android)
        );
        // Empty host.
        assert_eq!(resolve_selection(Some(&browser("a")), Some("h"), &[]), None);
        assert_eq!(resolve_selection(None, None, &[]), None);
    }

    // sdlint: proves a_cli_start_steals_nothing
    // sdlint: proves PaneSelection "an interactive open selects the page in the acting group; a quiet open sets the selection only of the browser's home groups, or Android's owner, that had none; no other group's selection or area changes"
    #[test]
    fn an_interactive_open_selects_the_page_and_a_quiet_one_keeps_the_selection() {
        let opened = browser("new");
        // Interactive (the acting group): takes the page.
        assert_eq!(
            selection_after_open(Some(browser("a")), &opened, true),
            Some(opened.clone())
        );
        assert_eq!(
            selection_after_open(None, &opened, true),
            Some(opened.clone())
        );
        // Quiet, or another group: keeps its selection.
        assert_eq!(
            selection_after_open(Some(PaneKind::Android), &opened, false),
            Some(PaneKind::Android)
        );
        // Quiet with no selection: takes the page.
        assert_eq!(selection_after_open(None, &opened, false), Some(opened));
    }

    // sdlint: proves PaneSelection "closing a page drops it from every group's selection, unless the page comes back for a save or reset restart"
    #[test]
    fn a_closed_page_drops_its_selection_unless_it_comes_back() {
        // The selected page closed: dropped.
        assert_eq!(
            selection_after_close(Some(browser("a")), &browser("a"), false),
            None
        );
        // Another page closed: kept.
        assert_eq!(
            selection_after_close(Some(browser("a")), &browser("b"), false),
            Some(browser("a"))
        );
        assert_eq!(
            selection_after_close(Some(browser("a")), &PaneKind::Android, false),
            Some(browser("a"))
        );
        assert_eq!(selection_after_close(None, &browser("a"), false), None);
        // A save or reset restart brings it back: kept.
        assert_eq!(
            selection_after_close(Some(browser("a")), &browser("a"), true),
            Some(browser("a"))
        );
    }

    #[test]
    fn a_page_is_coming_while_there_is_one_its_browser_wants_to_run_or_a_spawn_waits() {
        for has_page in [false, true] {
            for linked_wants_running in [None, Some(false), Some(true)] {
                for queued in [false, true] {
                    let page = PageFacts {
                        has_page,
                        linked_wants_running,
                        queued,
                    };
                    let want = has_page || linked_wants_running == Some(true) || queued;
                    assert_eq!(page.coming(), want, "{page:?}");
                    let key = BrowserKeyFacts::new(page, false, true, false);
                    assert_eq!((key.home, key.queued), (page.home(), queued));
                    assert!(key.panes_visible && !key.has_panes);
                    let key = BrowserKeyFacts::new(page, true, true, false);
                    assert_eq!((key.home, key.queued), (page.home(), true));
                }
            }
        }
    }

    #[test]
    fn the_home_fact_follows_the_page_then_the_wish_to_run_then_the_link() {
        let page = |has_page, linked_wants_running| {
            PageFacts {
                has_page,
                linked_wants_running,
                queued: false,
            }
            .home()
        };
        assert_eq!(page(true, Some(true)), HomeFact::Page);
        assert_eq!(page(true, Some(false)), HomeFact::Page);
        assert_eq!(page(false, Some(true)), HomeFact::Restarting);
        assert_eq!(page(false, Some(false)), HomeFact::Stopped);
        assert_eq!(page(false, None), HomeFact::None);
    }

    /// A group with no home, no page in the host and a hidden area.
    fn key_facts() -> BrowserKeyFacts {
        BrowserKeyFacts {
            home: HomeFact::None,
            queued: false,
            panes_visible: false,
            has_panes: false,
        }
    }

    // sdlint: proves PaneSelection "Alt-2 hides a visible area that shows a page or waits for a queued start of its home or its selected page, or shows the area with the home selected, starting or creating the home when it has no page"
    #[test]
    fn alt_2_hides_a_visible_area_that_shows_a_page_or_a_queued_start() {
        for home in [
            HomeFact::Page,
            HomeFact::Restarting,
            HomeFact::Stopped,
            HomeFact::None,
        ] {
            for (has_panes, queued) in [(true, false), (false, true), (true, true)] {
                let facts = BrowserKeyFacts {
                    home,
                    queued,
                    panes_visible: true,
                    has_panes,
                };
                assert_eq!(browser_key_step(facts), BrowserKeyStep::Hide, "{facts:?}");
            }
        }
    }

    // sdlint: proves PaneSelection "Alt-2 hides a visible area that shows a page or waits for a queued start of its home or its selected page, or shows the area with the home selected, starting or creating the home when it has no page"
    #[test]
    fn alt_2_hides_a_visible_empty_area_whose_selected_page_is_queued() {
        // The group selected a queued "New browser…" (or a stopped browser
        // queued by Start); its home is stopped or absent and the host is
        // empty. The key hides the area, which cancels that start, instead
        // of starting a home.
        for home in [
            PageFacts {
                has_page: false,
                linked_wants_running: Some(false),
                queued: false,
            },
            PageFacts {
                has_page: false,
                linked_wants_running: None,
                queued: false,
            },
        ] {
            let facts = BrowserKeyFacts::new(home, true, true, false);
            assert_eq!(browser_key_step(facts), BrowserKeyStep::Hide, "{facts:?}");
        }
    }

    // sdlint: proves PaneSelection "Alt-2 hides a visible area that shows a page or waits for a queued start of its home or its selected page, or shows the area with the home selected, starting or creating the home when it has no page"
    #[test]
    fn alt_2_otherwise_shows_the_home_by_what_the_home_is() {
        // Hidden area, and a visible but empty one with nothing queued: never
        // `Hide`, there is nothing to see.
        for (panes_visible, has_panes) in [(false, false), (false, true), (true, false)] {
            let step = |home| {
                browser_key_step(BrowserKeyFacts {
                    home,
                    panes_visible,
                    has_panes,
                    ..key_facts()
                })
            };
            assert_eq!(step(HomeFact::Page), BrowserKeyStep::Select);
            assert_eq!(step(HomeFact::Restarting), BrowserKeyStep::Show);
            assert_eq!(step(HomeFact::Stopped), BrowserKeyStep::Start);
            assert_eq!(step(HomeFact::None), BrowserKeyStep::Create);
        }
        // A start queued with the area hidden: the key shows the home.
        let queued = BrowserKeyFacts {
            home: HomeFact::Stopped,
            queued: true,
            ..key_facts()
        };
        assert_eq!(browser_key_step(queued), BrowserKeyStep::Start);
    }

    // sdlint: proves PaneHost "the host is the split's end child exactly while it has a page and the active area is visible"
    #[test]
    fn the_host_is_attached_exactly_while_it_has_a_page_and_the_active_area_is_visible() {
        use HostStep::{Attach, Detach, Keep};
        // (attached, has_page, active area visible) → step; every case.
        let table = [
            (false, false, None, Keep),
            (false, false, Some(false), Keep),
            (false, false, Some(true), Keep),
            (false, true, None, Keep),
            (false, true, Some(false), Keep),
            (false, true, Some(true), Attach),
            (true, false, None, Detach),
            (true, false, Some(false), Detach),
            (true, false, Some(true), Detach),
            (true, true, None, Detach),
            (true, true, Some(false), Detach),
            (true, true, Some(true), Keep),
        ];
        for (attached, has_page, active_visible, step) in table {
            assert_eq!(
                host_step(attached, has_page, active_visible),
                step,
                "{attached} {has_page} {active_visible:?}"
            );
        }
    }

    // sdlint: proves ShutdownPath "the state file is written before any browser is stopped"
    // sdlint: proves ShutdownPath "the state file is written before any browser is stopped"
    #[test]
    fn every_shutdown_step_is_in_the_plan_exactly_once() {
        // Every variant, by a match that stops compiling when one is added
        // without being listed here.
        let listed = |step: ShutdownStep| match step {
            ShutdownStep::ReadSplit
            | ShutdownStep::UnsetEndpoints
            | ShutdownStep::RetryMetas
            | ShutdownStep::EndRemoteMasters
            | ShutdownStep::SaveState
            | ShutdownStep::ExitBrowsers
            | ShutdownStep::StopAndroid => step,
        };
        let all = [
            ShutdownStep::ReadSplit,
            ShutdownStep::UnsetEndpoints,
            ShutdownStep::RetryMetas,
            ShutdownStep::EndRemoteMasters,
            ShutdownStep::SaveState,
            ShutdownStep::ExitBrowsers,
            ShutdownStep::StopAndroid,
        ]
        .map(listed);
        let plan = shutdown_plan();
        for step in all {
            let times = plan.iter().filter(|s| **s == step).count();
            assert_eq!(times, 1, "{step:?} in {plan:?}");
        }
        assert_eq!(plan.len(), all.len());
    }

    #[test]
    fn the_shutdown_saves_the_state_before_any_browser_is_stopped() {
        let plan = shutdown_plan();
        let at = |step| {
            let found: Vec<usize> = (0..plan.len()).filter(|i| plan[*i] == step).collect();
            assert_eq!(found.len(), 1, "{step:?} once in {plan:?}");
            found[0]
        };
        assert!(
            at(ShutdownStep::ReadSplit) < at(ShutdownStep::SaveState),
            "{plan:?}"
        );
        assert!(
            at(ShutdownStep::SaveState) < at(ShutdownStep::ExitBrowsers),
            "{plan:?}"
        );
        assert!(
            at(ShutdownStep::UnsetEndpoints) < at(ShutdownStep::ExitBrowsers),
            "{plan:?}"
        );
        assert!(
            at(ShutdownStep::RetryMetas) < at(ShutdownStep::ExitBrowsers),
            "{plan:?}"
        );
        assert!(
            at(ShutdownStep::SaveState) < at(ShutdownStep::StopAndroid),
            "{plan:?}"
        );
        at(ShutdownStep::EndRemoteMasters);
    }

    // sdlint: proves StateFile "the split is written globally and into every group, so an older version keeps the width"
    #[test]
    fn the_split_is_written_globally_and_into_every_group() {
        let saved = sample_state().with_split(512.0);
        assert_eq!(saved.browser_split, Some(512.0));
        assert!(!saved.groups.is_empty());
        for group in &saved.groups {
            assert_eq!(group.browser_split, 512.0, "group {}", group.id);
        }
        // An older reader takes the active group's split: the same width.
        let older = SavedState {
            browser_split: None,
            ..saved
        };
        assert_eq!(saved_split(&older), 512.0);
    }

    #[test]
    fn the_global_split_is_the_saved_one_else_the_saved_active_groups() {
        let mut saved = sample_state();
        // A file from before the global split: the active tab "bbb" is in
        // group 1, whose split stands in.
        assert_eq!(saved_split(&saved), 640.0);
        // The global value wins once there is one.
        saved.browser_split = Some(500.0);
        assert_eq!(saved_split(&saved), 500.0);
        // No active tab, or one whose group is gone: the default.
        saved.browser_split = None;
        saved.active = None;
        assert_eq!(saved_split(&saved), DEFAULT_BROWSER_SPLIT);
        saved.active = Some("bbb".into());
        saved.groups.retain(|g| g.id != 1);
        assert_eq!(saved_split(&saved), DEFAULT_BROWSER_SPLIT);
    }

    #[test]
    fn older_state_files_load_with_the_browser_in_front_and_no_sidebar_width() {
        let json = r#"{
            "groups": [{"id": 1, "name": "", "palette": 0}],
            "tabs": [], "active": null, "sidebar_visible": true
        }"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert!(!state.groups[0].android_front);
        assert_eq!(state.groups[0].selected, None);
        assert_eq!(state.groups[0].saved_selection(), None);
        assert_eq!(state.sidebar_width, None);
    }

    // sdlint: proves StateFile "each group's selected pane is written as Android or a browser uuid; android_front is read from older files and no longer written"
    // sdlint: proves PaneSelection restart_keeps(selected_pane)
    #[test]
    fn the_selection_and_the_sidebar_width_round_trip() {
        let mut state = SavedState::default();
        for (id, selected) in [
            (1, Some(PaneKind::Android)),
            (2, Some(PaneKind::Browser("b1".into()))),
            (3, None),
        ] {
            let mut group = SavedGroup::new(id, String::new(), 0);
            group.selected = selected;
            state.groups.push(group);
        }
        state.sidebar_width = Some(310);
        let back: SavedState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(back, state);
        assert_eq!(back.groups[0].saved_selection(), Some(PaneKind::Android));
        assert_eq!(
            back.groups[1].saved_selection(),
            Some(PaneKind::Browser("b1".into()))
        );
        assert_eq!(back.groups[2].saved_selection(), None);
        assert_eq!(back.sidebar_width, Some(310));
    }

    // sdlint: proves StateFile "each group's selected pane is written as Android or a browser uuid; android_front is read from older files and no longer written"
    // sdlint: proves PaneSelection "a saved selection is applied at start-up only when its page comes back with the restore, otherwise the group resolves to its home; a saved android_front without a selection reads as Android selected"
    #[test]
    fn a_0_9_0_android_front_is_read_as_android_selected_and_never_written() {
        let json = r#"{
            "groups": [{"id": 1, "name": "", "palette": 0, "android_front": true}],
            "tabs": [], "active": null, "sidebar_visible": true
        }"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert_eq!(state.groups[0].saved_selection(), Some(PaneKind::Android));
        let written = serde_json::to_string(&state).unwrap();
        assert!(!written.contains("android_front"), "{written}");
        // An explicit selection wins over the old flag.
        let mut group = state.groups[0].clone();
        group.selected = Some(PaneKind::Browser("b1".into()));
        assert_eq!(
            group.saved_selection(),
            Some(PaneKind::Browser("b1".into()))
        );
    }

    /// Groups 1..=4 for the restore tests: 1 and 2 share home "h" (with a
    /// model), 3 has the ephemeral home "gone" (no model), 4 is remote.
    fn selection_state(selections: [Option<PaneKind>; 4]) -> SavedState {
        let mut saved = SavedState::default();
        for (index, selected) in selections.into_iter().enumerate() {
            let id = index + 1;
            let mut group = SavedGroup::new(id, String::new(), 0);
            group.uuid = format!("g{id}");
            group.browser = match id {
                1 | 2 => Some("h".into()),
                3 => Some("gone".into()),
                _ => None,
            };
            group.host = (id == 4).then(|| "me@box".into());
            group.selected = selected;
            saved.groups.push(group);
        }
        saved
    }

    // sdlint: proves PaneSelection "a saved selection is applied at start-up only when its page comes back with the restore, otherwise the group resolves to its home; a saved android_front without a selection reads as Android selected"
    #[test]
    fn a_saved_browser_selection_applies_when_the_restore_starts_that_browser() {
        let browser = |uuid: &str| Some(PaneKind::Browser(uuid.into()));
        let saved = selection_state([browser("x"), browser("h"), browser("y"), None]);
        let has_model = |uuid: &str| ["h", "x", "y"].contains(&uuid);
        // "x" listed, "h" started as group 2's home; "y" not started.
        let starts = [
            RestoreStart::Browser("x".into()),
            RestoreStart::Home("g2".into()),
        ];
        let restored = |index: usize| {
            restored_selection(&saved, &saved.groups[index], &starts, has_model, None)
        };
        assert_eq!(restored(0), browser("x"));
        assert_eq!(restored(1), browser("h"));
        // Not coming back: the group resolves as before.
        assert_eq!(restored(2), None);
        // Group 1's home "h" comes through group 2's `Home` start too.
        let saved = selection_state([browser("h"), None, None, None]);
        assert_eq!(
            restored_selection(&saved, &saved.groups[0], &starts, has_model, None),
            browser("h")
        );
    }

    // sdlint: proves StateFile "each group's area visibility is written apart from whether its home should run; a file without it reads whether the home ran"
    #[test]
    fn the_area_visibility_is_saved_and_an_older_file_reads_browser_open() {
        let mut group = SavedGroup::new(1, String::new(), 0);
        // An older file: the home's flag stands in.
        assert!(!group.area_was_visible());
        group.browser_open = true;
        assert!(group.area_was_visible());
        // A newer one says it, whatever the home did.
        group.area_visible = Some(false);
        assert!(!group.area_was_visible());
        group.browser_open = false;
        group.area_visible = Some(true);
        assert!(group.area_was_visible());
        let json = serde_json::to_string(&group).unwrap();
        let back: SavedGroup = serde_json::from_str(&json).unwrap();
        assert_eq!(back.area_visible, Some(true));
        let old: SavedGroup =
            serde_json::from_str(r#"{"id": 1, "name": "", "palette": 0, "browser_open": true}"#)
                .unwrap();
        assert_eq!(old.area_visible, None);
        assert!(old.area_was_visible());
    }

    /// The active group 1, home "h", as the restore sees it.
    fn restoring(
        selected: Option<&PaneKind>,
        was_visible: bool,
        android_comes: bool,
    ) -> RestoringGroup<'_> {
        RestoringGroup {
            id: 1,
            home: Some("h"),
            selected,
            was_visible,
            android_comes,
        }
    }

    // sdlint: proves PaneSelection "at start-up the active group's area shows again when it was visible at the save and the page it showed comes back, and the start of that page runs first; every other group's area comes back hidden, and nothing starts that the restore would not start anyway"
    #[test]
    fn the_active_groups_selected_page_is_restored_first_and_shown() {
        // The group showed browser "x", not its home "h".
        let x = PaneKind::Browser("x".into());
        let pending = vec![
            PendingStart::Browser("y".into()),
            PendingStart::Home(1),
            PendingStart::Browser("x".into()),
        ];
        let home_of = |start: &PendingStart| match start {
            PendingStart::Home(1) => Some("h"),
            _ => None,
        };
        let run =
            |pending: &[PendingStart], group| restore_for_active(pending.to_vec(), home_of, group);
        let (order, shown) = run(&pending, Some(restoring(Some(&x), true, false)));
        assert_eq!(
            order,
            vec![
                PendingStart::Browser("x".into()),
                PendingStart::Home(1),
                PendingStart::Browser("y".into()),
            ]
        );
        assert!(shown);
        // Only "x" comes back, the home was stopped: still shown.
        let only_x = [
            PendingStart::Browser("y".into()),
            PendingStart::Browser("x".into()),
        ];
        let (order, shown) = run(&only_x, Some(restoring(Some(&x), true, false)));
        assert_eq!(order[0], PendingStart::Browser("x".into()));
        assert!(shown);
        // Hidden at the save: comes back hidden.
        assert!(!run(&pending, Some(restoring(Some(&x), false, false))).1);
        // No selection: the home, as before.
        let (order, shown) = run(&pending, Some(restoring(None, true, false)));
        assert_eq!(order[0], PendingStart::Home(1));
        assert!(shown);
        // Nothing for the group comes back: hidden; no active group: as is.
        let other = [PendingStart::Browser("y".into())];
        assert!(!run(&other, Some(restoring(None, true, false))).1);
        assert_eq!(run(&other, None), (other.to_vec(), false));
    }

    // sdlint: proves PaneSelection "at start-up the active group's area shows again when it was visible at the save and the page it showed comes back, and the start of that page runs first; every other group's area comes back hidden, and nothing starts that the restore would not start anyway"
    #[test]
    fn an_active_group_that_showed_android_shows_it_again() {
        let android = PaneKind::Android;
        let other = vec![PendingStart::Browser("y".into())];
        let run = |group| restore_for_active(other.clone(), |_: &PendingStart| None, Some(group));
        assert!(run(restoring(Some(&android), true, true)).1);
        assert!(!run(restoring(Some(&android), false, true)).1);
        assert!(!run(restoring(Some(&android), true, false)).1);
    }

    #[test]
    fn a_home_start_without_a_model_brings_back_no_saved_selection() {
        // Group 3's ephemeral home "gone" ended with the exit: its `Home`
        // start creates a new browser, which is not the one selected.
        let gone = Some(PaneKind::Browser("gone".into()));
        let saved = selection_state([None, None, gone, None]);
        let starts = [RestoreStart::Home("g3".into())];
        let has_model = |uuid: &str| uuid == "h";
        assert_eq!(
            restored_selection(&saved, &saved.groups[2], &starts, has_model, None),
            None
        );
    }

    // sdlint: proves PaneSelection "a saved selection is applied at start-up only when its page comes back with the restore, otherwise the group resolves to its home; a saved android_front without a selection reads as Android selected"
    #[test]
    fn a_saved_android_selection_applies_only_to_the_group_android_comes_back_in() {
        let android = Some(PaneKind::Android);
        let saved = selection_state([android.clone(), android.clone(), None, None]);
        let has_model = |_: &str| true;
        let restored = |index: usize, target| {
            restored_selection(&saved, &saved.groups[index], &[], has_model, target)
        };
        assert_eq!(restored(0, Some(1)), android);
        // Android comes back elsewhere, or not at all.
        assert_eq!(restored(1, Some(1)), None);
        assert_eq!(restored(0, None), None);
        // A 0.9.0 file's `android_front` counts as Android selected.
        let mut saved = selection_state([None, None, None, None]);
        saved.groups[0].android_front = true;
        assert_eq!(
            restored_selection(&saved, &saved.groups[0], &[], has_model, Some(1)),
            android
        );
    }

    #[test]
    fn a_group_without_a_saved_selection_restores_with_none() {
        let saved = selection_state([None, None, None, None]);
        let starts = [
            RestoreStart::Browser("h".into()),
            RestoreStart::Home("g1".into()),
        ];
        for group in &saved.groups {
            assert_eq!(
                restored_selection(&saved, group, &starts, |_| true, Some(group.id)),
                None
            );
        }
    }

    #[test]
    fn a_hidden_sidebar_keeps_the_width_it_had() {
        // A hidden sidebar's divider reports a meaningless position.
        assert_eq!(sidebar_width_to_save(true, 310, Some(220)), Some(310));
        assert_eq!(sidebar_width_to_save(false, 0, Some(310)), Some(310));
        assert_eq!(sidebar_width_to_save(false, 0, None), None);
        // Not laid out yet.
        assert_eq!(sidebar_width_to_save(true, 0, Some(310)), Some(310));
    }

    // sdlint: proves BrowserActions "a named start acts only on a stopped browser; the CLI's selects nothing, shows no area, takes no focus, overrides no queued start of the person"
    // sdlint: proves a_cli_start_steals_nothing
    #[test]
    fn a_named_start_acts_only_on_a_stopped_browser_and_the_cli_one_is_quiet() {
        for asker in [StartAsker::Menu, StartAsker::Cli] {
            assert_eq!(
                start_plan(asker, false),
                StartPlan {
                    start: false,
                    select_in_active: false,
                    show_area: false,
                    focus: false
                }
            );
        }
        assert_eq!(
            start_plan(StartAsker::Menu, true),
            StartPlan {
                start: true,
                select_in_active: true,
                show_area: true,
                focus: true
            }
        );
        assert_eq!(
            start_plan(StartAsker::Cli, true),
            StartPlan {
                start: true,
                select_in_active: false,
                show_area: false,
                focus: false
            }
        );
    }

    // sdlint: proves BrowserActions "a named start acts only on a stopped browser; the CLI's selects nothing, shows no area, takes no focus, overrides no queued start of the person"
    #[test]
    fn a_cli_start_never_overrides_a_start_the_person_queued() {
        use QueuedStart::{Cli, Key, Menu};
        // (asker, recorded before) → recorded after; every case.
        let table = [
            (StartAsker::Cli, None, Cli),
            (StartAsker::Cli, Some(Key), Key),
            (StartAsker::Cli, Some(Menu), Menu),
            (StartAsker::Cli, Some(Cli), Cli),
            (StartAsker::Menu, None, Menu),
            (StartAsker::Menu, Some(Key), Menu),
            (StartAsker::Menu, Some(Menu), Menu),
            (StartAsker::Menu, Some(Cli), Menu),
        ];
        for (asker, before, after) in table {
            assert_eq!(
                queued_by_after(asker, before),
                after,
                "{asker:?} {before:?}"
            );
        }
    }

    // sdlint: proves a_cli_start_steals_nothing
    #[test]
    fn a_quiet_open_shows_the_area_only_for_the_active_groups_first_pane() {
        assert!(quiet_open_visible(false, true, false));
        assert!(!quiet_open_visible(false, false, false));
        // An existing area keeps its state either way.
        assert!(!quiet_open_visible(false, true, true));
        assert!(quiet_open_visible(true, false, true));
        assert!(quiet_open_visible(true, true, true));
        // A visible area is visible whatever else is true (first pane, any group).
        assert!(quiet_open_visible(true, false, false));
        assert!(quiet_open_visible(true, true, false));
    }

    // --- shared browsers ---

    // sdlint: proves EndpointFanOut "a browser's endpoint is set in every local group whose home it is when it is ready, and unset in all of them when it stops"
    #[test]
    fn home_groups_are_the_groups_whose_home_is_the_browser() {
        assert_eq!(home_groups(&[], "b"), Vec::<usize>::new());
        assert_eq!(
            home_groups(&[(1, None), (2, Some("x"))], "b"),
            Vec::<usize>::new()
        );
        assert_eq!(home_groups(&[(1, None), (4, Some("b"))], "b"), vec![4]);
        assert_eq!(
            home_groups(&[(3, Some("b")), (1, Some("x")), (7, Some("b"))], "b"),
            vec![3, 7]
        );
    }

    // sdlint: proves EndpointFanOut "a remote group keeps a local home but never gets KABELSALAT_CDP"
    // sdlint: proves EndpointFanOut "a browser's endpoint is set in every local group whose home it is when it is ready, and unset in all of them when it stops"
    #[test]
    fn a_remote_group_never_gets_its_home_browsers_endpoint() {
        assert_eq!(endpoint_groups(&[], "b"), Vec::<usize>::new());
        assert_eq!(
            endpoint_groups(&[(1, Some("b"), false), (2, Some("x"), false)], "b"),
            vec![1]
        );
        // A remote group sharing the home gets nothing; the local ones do.
        assert_eq!(
            endpoint_groups(
                &[
                    (3, Some("b"), false),
                    (4, Some("b"), true),
                    (7, Some("b"), false)
                ],
                "b"
            ),
            vec![3, 7]
        );
        assert_eq!(
            endpoint_groups(&[(5, Some("b"), true)], "b"),
            Vec::<usize>::new()
        );
    }

    // sdlint: proves no_group_owns_a_browser
    // sdlint: proves BrowserActions "a pruned group's browsers whose origin it was are told; one still a home or the selection of a remaining group stays as it is without an origin; otherwise an ephemeral one is deleted and a persistent one stopped and kept"
    #[test]
    fn a_browser_is_in_use_elsewhere_as_a_home_or_a_selection() {
        let b = browser("b");
        let x = browser("x");
        // As a home.
        assert!(in_use_elsewhere("b", &[(None, None), (Some("b"), None)]));
        // As a selection.
        assert!(in_use_elsewhere("b", &[(Some("x"), Some(&b))]));
        // Neither.
        assert!(!in_use_elsewhere("b", &[]));
        assert!(!in_use_elsewhere(
            "b",
            &[(Some("x"), Some(&x)), (None, None)]
        ));
        // An Android selection is not a browser.
        assert!(!in_use_elsewhere("b", &[(None, Some(&PaneKind::Android))]));
    }

    // sdlint: proves BrowserActions "a New browser chosen before start-up maintenance is queued with its uuid, selected in the acting group, its name taken while it waits, and created when maintenance is done if the name is still free; it serves only the groups that selected it, is not listed among the open browsers, and is cancelled when its origin group is removed and no remaining group selected it"
    // sdlint: proves no_group_owns_a_browser
    #[test]
    fn a_prune_cancels_the_queued_new_browser_of_a_pruned_group_unless_another_selected_it() {
        let new = |origin: &str| PendingStart::New {
            uuid: "n".into(),
            name: "web".into(),
            origin: origin.into(),
        };
        let selected = PaneKind::Browser("n".into());
        let others = PaneKind::Browser("x".into());
        let nobody: [(Option<&str>, Option<&PaneKind>); 1] = [(Some("n"), Some(&others))];
        assert!(cancelled_by_prune(&new("g1"), &[], &["g1"], &nobody));
        assert!(!cancelled_by_prune(
            &new("g1"),
            &[],
            &["g1"],
            &[(None, Some(&selected))]
        ));
        assert!(!cancelled_by_prune(&new("g2"), &[], &["g1"], &nobody));
        // A pruned group's home goes by id; a browser with a model is its
        // model's to keep or drop (`origin_removals`).
        assert!(cancelled_by_prune(
            &PendingStart::Home(3),
            &[3],
            &["g1"],
            &[]
        ));
        assert!(!cancelled_by_prune(
            &PendingStart::Home(4),
            &[3],
            &["g1"],
            &[]
        ));
        assert!(!cancelled_by_prune(
            &PendingStart::Browser("b".into()),
            &[3],
            &["g1"],
            &[]
        ));
    }

    // sdlint: proves no_group_owns_a_browser
    // sdlint: proves BrowserActions "a pruned group's browsers whose origin it was are told; one still a home or the selection of a remaining group stays as it is without an origin; otherwise an ephemeral one is deleted and a persistent one stopped and kept"
    #[test]
    fn a_prune_tells_every_browser_of_a_pruned_origin_whether_it_is_kept() {
        let b = browser("sel");
        let origins = [
            // Of a pruned origin, a remaining group's home: kept.
            ("home", Some("gone")),
            // Of a pruned origin, a remaining group's selection: kept.
            ("sel", Some("gone")),
            // Of a pruned origin, used by no remaining group: not kept.
            ("idle", Some("gone")),
            // Of the other pruned origin.
            ("idle2", Some("gone2")),
            // Of a remaining origin (say, the pruned group's adopted home):
            // its origin is not gone, it hears nothing.
            ("adopted", Some("stays")),
            // Without an origin.
            ("none", None),
        ];
        let remaining = [(Some("home"), None), (None, Some(&b))];
        assert_eq!(
            origin_removals(&["gone", "gone2"], &origins, &remaining),
            vec![
                ("home".to_string(), true),
                ("sel".to_string(), true),
                ("idle".to_string(), false),
                ("idle2".to_string(), false),
            ]
        );
        assert_eq!(
            origin_removals(&[], &origins, &remaining),
            Vec::<(String, bool)>::new()
        );
    }

    // sdlint: proves PaneHost "a page removed while its browser still wants to run keeps its strip position and comes back there; the slot is given up when the browser is gone, doomed, or settles stopped"
    #[test]
    fn a_restart_is_given_up_once_the_browser_no_longer_wants_to_run_without_a_page() {
        // A save's or reset's restart under way: its slot and selections stay.
        assert!(!restart_given_up(true, false));
        // Back with its page.
        assert!(!restart_given_up(true, true));
        // The restart failed (stopped), or the browser is gone or doomed.
        assert!(restart_given_up(false, false));
        // A page still in the host is not given up.
        assert!(!restart_given_up(false, true));
    }

    fn restore_state(open_browsers: Option<&[&str]>) -> SavedState {
        let group = |id: usize, uuid: &str, open: bool, home: Option<&str>| SavedGroup {
            uuid: uuid.into(),
            browser_open: open,
            browser: home.map(String::from),
            ..SavedGroup::new(id, String::new(), 0)
        };
        SavedState {
            groups: vec![
                // A persistent home that was open.
                group(0, "g-p", true, Some("p")),
                // An ephemeral home that was open: gone after the exit.
                group(1, "g-e", true, Some("e")),
                // Open without a home yet.
                group(2, "g-n", true, None),
                // A home that was not open.
                group(3, "g-s", false, Some("s")),
            ],
            open_browsers: open_browsers
                .map(|uuids| uuids.iter().map(|uuid| uuid.to_string()).collect()),
            ..SavedState::default()
        }
    }

    fn has_model(uuid: &str) -> bool {
        ["p", "s", "q", "r"].contains(&uuid)
    }

    // sdlint: proves StateFile "the restore starts each listed browser that has a model, in order, then each group's home that ran and is not covered, a shared home once; a file without the list restores the homes only"
    #[test]
    fn an_old_state_file_restores_the_open_homes_only() {
        use RestoreStart::*;
        assert_eq!(
            restore_starts(&restore_state(None), has_model),
            vec![Home("g-p".into()), Home("g-e".into()), Home("g-n".into())]
        );
    }

    // sdlint: proves StateFile "the restore starts each listed browser that has a model, in order, then each group's home that ran and is not covered, a shared home once; a file without the list restores the homes only"
    #[test]
    fn the_open_browsers_restore_in_order_then_the_homes_they_do_not_cover() {
        use RestoreStart::*;
        // Listed persistent browsers in order; a listed uuid without a model
        // (an ephemeral one, or a deleted profile) is dropped; the ephemeral
        // home is recreated as `Home`; a home also listed gets no `Home`; a
        // duplicate is dropped.
        let saved = restore_state(Some(&["r", "e", "p", "gone", "q", "r"]));
        assert_eq!(
            restore_starts(&saved, has_model),
            vec![
                Browser("r".into()),
                Browser("p".into()),
                Browser("q".into()),
                Home("g-e".into()),
                Home("g-n".into()),
            ]
        );
    }

    // sdlint: proves StateFile "the restore starts each listed browser that has a model, in order, then each group's home that ran and is not covered, a shared home once; a file without the list restores the homes only"
    #[test]
    fn two_groups_with_one_open_home_start_it_once() {
        use RestoreStart::*;
        let mut saved = restore_state(Some(&["p"]));
        saved.groups[3].browser = Some("p".into());
        saved.groups[3].browser_open = true;
        assert_eq!(
            restore_starts(&saved, has_model),
            vec![Browser("p".into()), Home("g-e".into()), Home("g-n".into())]
        );
    }

    #[test]
    fn a_listed_file_leaves_an_unlisted_home_with_a_model_stopped() {
        use RestoreStart::*;
        // `open_browsers` names every browser that wanted to run, so a home
        // with a model that is not listed was not running, whatever
        // `browser_open` says.
        let mut saved = restore_state(Some(&[]));
        saved.groups[3].browser_open = true;
        assert_eq!(
            restore_starts(&saved, has_model),
            vec![Home("g-e".into()), Home("g-n".into())]
        );
    }

    #[test]
    fn two_groups_sharing_a_home_in_an_old_file_start_it_once() {
        use RestoreStart::*;
        // A pre-phase-4 file names no open browsers, so both groups of the
        // shared home `p` would get a `Home`: the second one is dropped,
        // since its home is the same browser with a model.
        let mut saved = restore_state(None);
        saved.groups[3].browser = Some("p".into());
        saved.groups[3].browser_open = true;
        assert_eq!(
            restore_starts(&saved, has_model),
            vec![Home("g-p".into()), Home("g-e".into()), Home("g-n".into())]
        );
        // Two groups whose shared home has no model each choose a new one.
        let mut saved = restore_state(None);
        saved.groups[2].browser = Some("e".into());
        assert_eq!(
            restore_starts(&saved, has_model),
            vec![Home("g-p".into()), Home("g-e".into()), Home("g-n".into())]
        );
    }

    #[test]
    fn a_pending_home_start_serves_its_own_group() {
        let start = PendingStart::Home(3);
        assert!(start_serves(&start, None, 3, None, None));
        assert!(start_serves(&start, None, 3, Some("b"), None));
        assert!(!start_serves(&start, None, 4, None, None));
    }

    #[test]
    fn a_pending_home_start_serves_the_groups_sharing_that_home() {
        // Group 3's home start brings up `b`, which group 4 has as its home
        // too (a restore deduplicated by home, `restore_starts`).
        let start = PendingStart::Home(3);
        assert!(start_serves(&start, Some("b"), 4, Some("b"), None));
        assert!(!start_serves(&start, Some("b"), 4, Some("c"), None));
        assert!(!start_serves(&start, Some("b"), 4, None, None));
        // A group without a home shares nothing.
        assert!(!start_serves(&start, None, 4, None, None));
    }

    #[test]
    fn a_pending_browser_start_serves_the_groups_whose_home_or_selection_it_is() {
        let start = PendingStart::Browser("b".into());
        let b = PaneKind::Browser("b".into());
        let c = PaneKind::Browser("c".into());
        assert!(start_serves(&start, None, 1, Some("b"), None));
        assert!(start_serves(&start, None, 1, None, Some(&b)));
        assert!(start_serves(&start, None, 1, Some("a"), Some(&b)));
        assert!(!start_serves(&start, None, 1, Some("a"), Some(&c)));
        assert!(!start_serves(
            &start,
            None,
            1,
            None,
            Some(&PaneKind::Android)
        ));
        assert!(!start_serves(&start, None, 1, None, None));
    }

    fn queued_new(uuid: &str, name: &str) -> PendingStart {
        PendingStart::New {
            uuid: uuid.into(),
            name: name.into(),
            origin: "g1".into(),
        }
    }

    // sdlint: proves BrowserActions "a New browser chosen before start-up maintenance is queued with its uuid, selected in the acting group, its name taken while it waits, and created when maintenance is done if the name is still free; it serves only the groups that selected it, is not listed among the open browsers, and is cancelled when its origin group is removed and no remaining group selected it"
    #[test]
    fn a_queued_new_browser_serves_the_groups_that_selected_it() {
        let start = queued_new("n", "web");
        let n = PaneKind::Browser("n".into());
        let c = PaneKind::Browser("c".into());
        assert!(start_serves(&start, None, 1, None, Some(&n)));
        assert!(start_serves(&start, None, 1, Some("h"), Some(&n)));
        assert!(!start_serves(&start, None, 1, Some("h"), Some(&c)));
        assert!(!start_serves(&start, None, 1, Some("h"), None));
        assert!(!start_serves(
            &start,
            None,
            1,
            None,
            Some(&PaneKind::Android)
        ));
    }

    // sdlint: proves BrowserActions "a New browser chosen before start-up maintenance is queued with its uuid, selected in the acting group, its name taken while it waits, and created when maintenance is done if the name is still free; it serves only the groups that selected it, is not listed among the open browsers, and is cancelled when its origin group is removed and no remaining group selected it"
    #[test]
    fn a_queued_new_browser_is_not_among_the_open_browsers() {
        // It has no meta yet, and a non-home ephemeral browser is never
        // recreated by a restore.
        let pending = [queued_new("n", "web"), PendingStart::Browser("q".into())];
        assert_eq!(
            open_browsers(&[], &[], &pending, |_| None, |_| true),
            vec!["q"]
        );
    }

    // sdlint: proves BrowserActions "a New browser chosen before start-up maintenance is queued with its uuid, selected in the acting group, its name taken while it waits, and created when maintenance is done if the name is still free; it serves only the groups that selected it, is not listed among the open browsers, and is cancelled when its origin group is removed and no remaining group selected it"
    #[test]
    fn the_names_of_queued_new_browsers_are_taken() {
        let pending = [
            PendingStart::Home(2),
            queued_new("n", "web"),
            PendingStart::Browser("q".into()),
            queued_new("m", "web 2"),
        ];
        assert_eq!(queued_names(&pending), vec!["web", "web 2"]);
        assert!(queued_names(&[]).is_empty());
    }

    #[test]
    fn the_open_browsers_follow_the_strip_with_restarting_ones_in_their_slots() {
        let strip = ["a".to_string(), "b".into(), "c".into()];
        // `r` restarts from a save at position 1, `s` at the end.
        let slots = [("s".to_string(), 9), ("r".to_string(), 1)];
        let wanting = |uuid: &str| uuid != "c";
        assert_eq!(
            open_browsers(&strip, &slots, &[], |_| None, wanting),
            vec!["a", "r", "b", "s"]
        );
    }

    #[test]
    fn the_open_browsers_include_the_queued_starts_after_the_strip() {
        let strip = ["a".to_string()];
        let pending = [
            PendingStart::Home(2),
            PendingStart::Home(5),
            PendingStart::Browser("q".into()),
            PendingStart::Browser("a".into()),
        ];
        // Group 2's home is `h`; group 5 has none yet (its `browser_open`
        // brings it back as a `Home`).
        let home_of = |id: usize| (id == 2).then(|| "h".to_string());
        // A queued start is open even though its model does not want to run
        // yet: a crash before it ran must not lose it.
        assert_eq!(
            open_browsers(&strip, &[], &pending, home_of, |uuid| uuid == "a"),
            vec!["a", "h", "q"]
        );
    }

    // sdlint: proves StateFile "state.json holds no browser list of its own: per group only the home's uuid and whether it wants to run, globally the browsers that want to run in strip order"
    // sdlint: proves PaneHost restart_keeps(browser_split)
    #[test]
    fn the_global_split_and_the_open_browsers_survive_save_and_load() {
        let dir = tmp_dir("global-split");
        let path = dir.join("state.json");
        let mut state = sample_state();
        state.browser_split = Some(512.0);
        state.open_browsers = Some(vec!["b2".into(), "b1".into()]);
        save(&state, &path).unwrap();
        let back = load(&path);
        assert_eq!(back.browser_split, Some(512.0));
        assert_eq!(
            back.open_browsers,
            Some(vec!["b2".to_string(), "b1".to_string()])
        );
        assert_eq!(back, state);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_state_file_loads_without_a_global_split_or_open_browsers() {
        let json = r#"{
            "groups": [{"id": 1, "name": "w", "palette": 0, "browser_split": 640.0}],
            "tabs": [], "active": null, "sidebar_visible": true
        }"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert_eq!(state.browser_split, None);
        assert_eq!(state.open_browsers, None);
        assert_eq!(state.groups[0].browser_split, 640.0);
        assert_eq!(SavedState::default().browser_split, None);
        assert_eq!(SavedState::default().open_browsers, None);
    }

    // sdlint: proves PaneHost "in the active group the home's tab is titled with · home; every tab carries its origin group's dot, grey without one, and a persistent one the lock"
    #[test]
    fn an_origin_dot_is_a_filled_circle_in_its_colour() {
        let rgb = [0x1c, 0x71, 0xd8];
        for size in [8_u32, 15, 16] {
            let pixels = dot_rgba(rgb, size);
            assert_eq!(pixels.len(), (size * size * 4) as usize, "size {size}");
            let at = |x: u32, y: u32| {
                let i = ((y * size + x) * 4) as usize;
                [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
            };
            let centre = at(size / 2, size / 2);
            assert_eq!(centre, [rgb[0], rgb[1], rgb[2], 255], "size {size}");
            for (x, y) in [(0, 0), (size - 1, 0), (0, size - 1), (size - 1, size - 1)] {
                assert_eq!(at(x, y)[3], 0, "size {size} corner {x},{y}");
            }
        }
        assert!(dot_rgba(rgb, 0).is_empty());
    }

    // --- overview mode ---

    #[test]
    fn old_group_without_overview_fields_loads_with_none_and_false() {
        // A state.json written before overview mode existed: no root, mode off.
        let json = r#"{
            "groups": [{"id": 1, "name": "w", "palette": 0, "host": "me@box"}],
            "tabs": [], "active": null, "sidebar_visible": true
        }"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert_eq!(state.groups[0].overview_root, None);
        assert!(!state.groups[0].overview_mode);
    }

    #[test]
    fn overview_fields_survive_save_and_load() {
        let dir = tmp_dir("overview-fields");
        let path = dir.join("state.json");
        let mut state = sample_state();
        state.groups[1].overview_root = Some(PathBuf::from("/home/me/docs"));
        state.groups[1].overview_mode = true;
        save(&state, &path).unwrap();
        let back = load(&path);
        assert_eq!(
            back.groups[1].overview_root.as_deref(),
            Some(Path::new("/home/me/docs"))
        );
        assert!(back.groups[1].overview_mode);
        assert_eq!(back.groups[0].overview_root, None);
        assert!(!back.groups[0].overview_mode);
        assert_eq!(back, state);
        let _ = fs::remove_dir_all(&dir);
    }

    // --- browser link ---

    // sdlint: proves StateFile "state.json holds no browser list of its own: per group only the home's uuid and whether it wants to run, globally the browsers that want to run in strip order"
    // sdlint: proves HomeLinks restart_keeps(home_link)
    #[test]
    fn browser_link_survives_save_and_load() {
        let dir = tmp_dir("browser-link");
        let path = dir.join("state.json");
        let mut state = sample_state();
        state.groups[1].browser = Some("b-uuid".into());
        save(&state, &path).unwrap();
        let back = load(&path);
        assert_eq!(back.groups[1].browser.as_deref(), Some("b-uuid"));
        assert_eq!(back.groups[0].browser, None);
        assert_eq!(back, state);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_group_browser_link_loads_as_written_and_as_none_when_absent_or_null() {
        let load = |link: &str| {
            let json = format!(
                r#"{{
                    "groups": [{{"id": 1, "name": "w", "palette": 0, "browser_open": true{link}}}],
                    "tabs": [], "active": null, "sidebar_visible": true
                }}"#
            );
            let state: SavedState = serde_json::from_str(&json).unwrap();
            state.groups[0].browser.clone()
        };
        // An old state file, without the field.
        assert_eq!(load(""), None);
        assert_eq!(load(r#", "browser": null"#), None);
        assert_eq!(load(r#", "browser": "b1""#), Some("b1".to_string()));
    }

    #[test]
    fn saved_group_new_has_no_overview() {
        let group = SavedGroup::new(1, "x".into(), 0);
        assert_eq!(group.overview_root, None);
        assert!(!group.overview_mode);
    }
}
