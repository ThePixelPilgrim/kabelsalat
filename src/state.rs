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
    /// Whether this group had a browser pane when the app last exited. Restored
    /// browsers are spawned fresh; Chromium restores its own session from the
    /// profile directory. `serde(default)` so older state files load with
    /// `false` (no browser).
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
    /// Whether the Android pane, not the browser, was in front of this
    /// group's pane area. `serde(default)` so older state files load with
    /// the browser in front.
    #[serde(default)]
    pub android_front: bool,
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
            browser: None,
        }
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

/// One kind of pane a group's pane area can hold; at most one of each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneKind {
    Browser,
    Android,
}

impl PaneKind {
    /// The tab title in the pane area.
    pub fn title(self) -> &'static str {
        match self {
            Self::Browser => "Browser",
            Self::Android => "Android",
        }
    }

    /// The GTK widget name a pane carries, so a tab-view page can be mapped
    /// back to its kind from its child widget.
    pub fn widget_name(self) -> &'static str {
        match self {
            Self::Browser => "pane-browser",
            Self::Android => "pane-android",
        }
    }

    /// Inverse of [`PaneKind::widget_name`]. Pure.
    pub fn from_widget_name(name: &str) -> Option<Self> {
        [Self::Browser, Self::Android]
            .into_iter()
            .find(|kind| kind.widget_name() == name)
    }

    /// The other kind.
    pub fn other(self) -> Self {
        match self {
            Self::Browser => Self::Android,
            Self::Android => Self::Browser,
        }
    }
}

/// What Alt+2 does to the active group's pane area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserKeyStep {
    /// No browser coming: start one (the linked browser's `Event::Start`,
    /// or a new one), in front, area visible.
    Spawn,
    /// Browser to the front, area visible.
    Front,
    /// The browser restarts by itself (a save or reset): mark the area
    /// visible with the browser in front, so its page comes back shown.
    Show,
    /// Hide the area; every pane keeps running.
    Hide,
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
}

/// What Alt+2 looks at in the active group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserKeyFacts {
    /// The group's browser has a running Chromium, so a page.
    pub has_page: bool,
    /// Whether the linked browser wants to run; `None` without a link.
    pub linked_wants_running: Option<bool>,
    /// A spawn for the group waits for start-up maintenance.
    pub queued: bool,
    pub panes_visible: bool,
    /// Any pane is open in the area.
    pub has_panes: bool,
}

impl BrowserKeyFacts {
    /// The facts of a group whose page is as `page` says.
    pub fn new(page: PageFacts, panes_visible: bool, has_panes: bool) -> Self {
        BrowserKeyFacts {
            has_page: page.has_page,
            linked_wants_running: page.linked_wants_running,
            queued: page.queued,
            panes_visible,
            has_panes,
        }
    }
}

/// Alt+2 toggles the pane area as a whole: a visible area that shows
/// something (a pane, or a spawn queued behind start-up maintenance, which
/// hiding cancels) hides, whichever pane is in front and whether or not a
/// browser exists. Otherwise the area shows with the browser in front: its
/// page if it has one; the page the restart of a save or reset brings
/// (`Show`, no start); or a start (`Spawn`) when nothing is coming — also
/// on an area marked visible with nothing in it, which the user cannot see
/// to hide. Pure.
pub fn browser_key_step(facts: BrowserKeyFacts) -> BrowserKeyStep {
    if facts.panes_visible && (facts.has_panes || facts.queued) {
        BrowserKeyStep::Hide
    } else if facts.has_page {
        BrowserKeyStep::Front
    } else if facts.linked_wants_running == Some(true) {
        BrowserKeyStep::Show
    } else {
        BrowserKeyStep::Spawn
    }
}

/// The front pane after `opened` joined the area. An interactive open puts it
/// in front; a quiet one (CLI, restore) leaves the front alone unless there
/// is no other pane to be in front, or `opened` is the pane that was in
/// front at the last save (`wanted`) and is only now coming back. The caller
/// guarantees `opened` was not already open. Pure.
pub fn front_after_open(
    front: PaneKind,
    opened: PaneKind,
    other_open: bool,
    quiet: bool,
    wanted: Option<PaneKind>,
) -> PaneKind {
    if quiet && other_open && wanted != Some(opened) {
        front
    } else {
        opened
    }
}

/// What `SavedGroup::android_front` is written as: the pane still owed its
/// front place by a pending restore (`wanted`), else the one in front. Pure.
pub fn android_front_to_save(front: PaneKind, wanted: Option<PaneKind>) -> bool {
    wanted.unwrap_or(front) == PaneKind::Android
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

/// The front pane after `closed` left the area: the remaining pane when the
/// closed one was in front, otherwise unchanged. The caller guarantees
/// `closed` was open. Pure.
pub fn front_after_close(front: PaneKind, closed: PaneKind, other_open: bool) -> PaneKind {
    if front == closed && other_open {
        closed.other()
    } else {
        front
    }
}

/// Whether the area is visible after a quiet open: an existing area keeps its
/// state; a first pane shows only in the active group, as a CLI-opened
/// browser always has. Invariant: a quiet open never hides the area, so
/// `panes_visible` true always yields true. Pure.
pub fn quiet_open_visible(panes_visible: bool, group_active: bool, other_open: bool) -> bool {
    panes_visible || (group_active && !other_open)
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
                    android_front: true,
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

    #[test]
    fn pane_kinds_round_trip_through_their_widget_names() {
        for kind in [PaneKind::Browser, PaneKind::Android] {
            assert_eq!(PaneKind::from_widget_name(kind.widget_name()), Some(kind));
        }
        assert_eq!(PaneKind::from_widget_name(""), None);
        assert_eq!(PaneKind::from_widget_name("KstWaylandPane"), None);
        assert_eq!(PaneKind::Browser.title(), "Browser");
        assert_eq!(PaneKind::Android.title(), "Android");
        assert_eq!(PaneKind::Browser.other(), PaneKind::Android);
        assert_eq!(PaneKind::Android.other(), PaneKind::Browser);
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
                    let key = BrowserKeyFacts::new(page, true, false);
                    assert_eq!(
                        (key.has_page, key.linked_wants_running, key.queued),
                        (has_page, linked_wants_running, queued)
                    );
                    assert!(key.panes_visible && !key.has_panes);
                }
            }
        }
    }

    /// A group with no pane, no browser and a hidden area.
    fn key_facts() -> BrowserKeyFacts {
        BrowserKeyFacts {
            has_page: false,
            linked_wants_running: None,
            queued: false,
            panes_visible: false,
            has_panes: false,
        }
    }

    #[test]
    fn alt_2_toggles_the_pane_area_as_a_whole() {
        use BrowserKeyStep::*;
        let page = BrowserKeyFacts {
            has_page: true,
            linked_wants_running: Some(true),
            has_panes: true,
            ..key_facts()
        };
        // Area visible: hide it, whichever pane is in front, browser or not.
        let visible = |facts: BrowserKeyFacts| BrowserKeyFacts {
            panes_visible: true,
            ..facts
        };
        assert_eq!(browser_key_step(visible(page)), Hide);
        let android_only = BrowserKeyFacts {
            has_panes: true,
            ..key_facts()
        };
        assert_eq!(browser_key_step(visible(android_only)), Hide);
        // Area hidden with a browser page: show it with the browser in front.
        assert_eq!(browser_key_step(page), Front);
        // Area hidden, no browser: spawn one (Android-only or empty group).
        assert_eq!(browser_key_step(android_only), Spawn);
        assert_eq!(browser_key_step(key_facts()), Spawn);
    }

    #[test]
    fn alt_2_during_a_save_or_reset_shows_the_area_for_the_restart() {
        use BrowserKeyStep::*;
        // No page yet, the linked browser wants to run: its page comes with
        // the restart. Nothing visible to hide, so the area is shown.
        let restarting = BrowserKeyFacts {
            linked_wants_running: Some(true),
            ..key_facts()
        };
        assert_eq!(browser_key_step(restarting), Show);
        let marked = BrowserKeyFacts {
            panes_visible: true,
            ..restarting
        };
        assert_eq!(browser_key_step(marked), Show);
        // Another pane is showing: the area hides as always.
        let with_android = BrowserKeyFacts {
            has_panes: true,
            ..marked
        };
        assert_eq!(browser_key_step(with_android), Hide);
    }

    #[test]
    fn alt_2_starts_a_browser_that_does_not_want_to_run() {
        use BrowserKeyStep::*;
        // Linked but stopped (closed, or a save that ended with `Stay`): the
        // start turns into `Event::Start`, even on an area left marked
        // visible with nothing in it.
        let stopped = BrowserKeyFacts {
            linked_wants_running: Some(false),
            ..key_facts()
        };
        assert_eq!(browser_key_step(stopped), Spawn);
        let marked = BrowserKeyFacts {
            panes_visible: true,
            ..stopped
        };
        assert_eq!(browser_key_step(marked), Spawn);
        // Not linked: a new browser, likewise.
        let unlinked = BrowserKeyFacts {
            panes_visible: true,
            ..key_facts()
        };
        assert_eq!(browser_key_step(unlinked), Spawn);
    }

    #[test]
    fn alt_2_on_a_spawn_queued_before_maintenance_hides_and_cancels_it() {
        use BrowserKeyStep::*;
        let queued = BrowserKeyFacts {
            queued: true,
            panes_visible: true,
            ..key_facts()
        };
        assert_eq!(browser_key_step(queued), Hide);
        // Queued by a restore with the area hidden: the key shows it.
        let hidden = BrowserKeyFacts {
            panes_visible: false,
            ..queued
        };
        assert_eq!(browser_key_step(hidden), Spawn);
    }

    #[test]
    fn an_opened_pane_goes_in_front_unless_it_opened_quietly_next_to_another() {
        // Interactive open: always in front.
        assert_eq!(
            front_after_open(PaneKind::Browser, PaneKind::Android, true, false, None),
            PaneKind::Android
        );
        // Quiet (CLI, restore) next to another pane: front untouched.
        assert_eq!(
            front_after_open(PaneKind::Browser, PaneKind::Android, true, true, None),
            PaneKind::Browser
        );
        // Quiet but alone: nothing else can be in front.
        assert_eq!(
            front_after_open(PaneKind::Browser, PaneKind::Android, false, true, None),
            PaneKind::Android
        );
    }

    #[test]
    fn a_pane_opened_after_the_last_one_closed_replaces_the_stale_front() {
        // The Android pane closed last, leaving `front` stale at Android.
        let front = front_after_close(PaneKind::Android, PaneKind::Android, false);
        for quiet in [false, true] {
            assert_eq!(
                front_after_open(front, PaneKind::Browser, false, quiet, None),
                PaneKind::Browser
            );
        }
    }

    #[test]
    fn a_restored_pane_that_was_in_front_takes_the_front_back() {
        // Restore opens the browser first and Android later, both quietly.
        // Android was in front at the last save: it gets the front back.
        assert_eq!(
            front_after_open(
                PaneKind::Browser,
                PaneKind::Android,
                true,
                true,
                Some(PaneKind::Android)
            ),
            PaneKind::Android
        );
        // The other pane opening later does not take it away again.
        assert_eq!(
            front_after_open(
                PaneKind::Android,
                PaneKind::Browser,
                true,
                true,
                Some(PaneKind::Android)
            ),
            PaneKind::Android
        );
    }

    #[test]
    fn the_saved_front_is_the_wanted_one_while_a_restore_is_pending() {
        // Android still booting: the browser is in front for now, but the
        // state file must keep saying Android.
        assert!(android_front_to_save(
            PaneKind::Browser,
            Some(PaneKind::Android)
        ));
        assert!(!android_front_to_save(
            PaneKind::Android,
            Some(PaneKind::Browser)
        ));
        assert!(android_front_to_save(PaneKind::Android, None));
        assert!(!android_front_to_save(PaneKind::Browser, None));
    }

    #[test]
    fn older_state_files_load_with_the_browser_in_front_and_no_sidebar_width() {
        let json = r#"{
            "groups": [{"id": 1, "name": "", "palette": 0}],
            "tabs": [], "active": null, "sidebar_visible": true
        }"#;
        let state: SavedState = serde_json::from_str(json).unwrap();
        assert!(!state.groups[0].android_front);
        assert_eq!(state.sidebar_width, None);
    }

    #[test]
    fn the_front_pane_and_the_sidebar_width_round_trip() {
        let mut state = SavedState::default();
        let mut group = SavedGroup::new(1, String::new(), 0);
        group.android_front = true;
        state.groups.push(group);
        state.sidebar_width = Some(310);
        let back: SavedState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(back.groups[0].android_front);
        assert_eq!(back.sidebar_width, Some(310));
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

    #[test]
    fn closing_the_front_pane_fronts_the_other_one() {
        assert_eq!(
            front_after_close(PaneKind::Android, PaneKind::Android, true),
            PaneKind::Browser
        );
        // Closing the pane behind changes nothing.
        assert_eq!(
            front_after_close(PaneKind::Android, PaneKind::Browser, true),
            PaneKind::Android
        );
        // Nothing left: the value no longer matters, and is left alone.
        assert_eq!(
            front_after_close(PaneKind::Android, PaneKind::Android, false),
            PaneKind::Android
        );
    }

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
