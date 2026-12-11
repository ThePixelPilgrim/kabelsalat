//! Pure helpers for the persistent browser profiles: incarnation tokens,
//! the SingletonLock owner check, the spawn gate, and the disk layout of
//! `<state_dir>/browser-profiles/` with its start-up plans (sweep, migration,
//! links). File I/O happens only below a directory the caller passes in.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One browser incarnation. Only [`TokenSource::next`] makes one, so a
/// message can carry a token back but never fabricate one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Token(u64);

/// Hands out tokens that never repeat within one app run.
#[derive(Debug, Default)]
pub struct TokenSource {
    next: u64,
}

impl TokenSource {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Token {
        let token = Token(self.next);
        self.next = self.next.wrapping_add(1);
        token
    }
}

/// Whether a message stamped `got` belongs to the group's current browser.
pub fn token_current(current: Option<Token>, got: Token) -> bool {
    current == Some(got)
}

/// The pid owning a profile's `SingletonLock`, if it is ours and alive.
///
/// `link_target` is the symlink's target, `<hostname>-<pid>`. The owner counts
/// only if the hostname is `hostname` and `<proc_root>/<pid>/cmdline`
/// (NUL-separated) holds an argument equal to `--user-data-dir=<p>` for one of
/// `profile_paths`.
pub fn lock_owner(
    link_target: &str,
    hostname: &str,
    proc_root: &Path,
    profile_paths: &[&Path],
) -> Option<u32> {
    let (host, pid) = link_target.rsplit_once('-')?;
    if host != hostname {
        return None;
    }
    let pid: u32 = pid.parse().ok()?;
    let cmdline = std::fs::read(proc_root.join(pid.to_string()).join("cmdline")).ok()?;
    let owns = cmdline.split(|&b| b == 0).any(|arg| {
        profile_paths.iter().any(|p| {
            let mut want = b"--user-data-dir=".to_vec();
            want.extend_from_slice(p.as_os_str().as_encoded_bytes());
            arg == want.as_slice()
        })
    });
    owns.then_some(pid)
}

/// Whether a browser may spawn now or must wait for start-up maintenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnGate {
    Now,
    Queue,
}

pub fn spawn_gate(maintenance_done: bool) -> SpawnGate {
    if maintenance_done {
        SpawnGate::Now
    } else {
        SpawnGate::Queue
    }
}

/// The pre-phase-2 profile root, `<state_dir>/browsers/<group-uuid>`.
pub const OLD_ROOT: &str = "browsers";
/// The browser root, `<state_dir>/browser-profiles/<browser-uuid>`.
pub const ROOT: &str = "browser-profiles";
const META_FILE: &str = "meta.json";
const META_TMP: &str = ".meta.json.tmp";
const PROFILE_DIR: &str = "profile";

/// A browser's identity, `<browser dir>/meta.json`. Unknown fields are
/// ignored on read, so a newer meta still loads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserMeta {
    pub uuid: String,
    /// The group's name at creation.
    pub name: String,
    /// The group uuid the browser was created for; `None` = no group.
    pub origin_group: Option<String>,
    /// The old directory name (a group uuid) under [`OLD_ROOT`].
    pub migrated_from: Option<String>,
    /// The browser candidate name the profile is pinned to; `None` until the
    /// first start.
    #[serde(default)]
    pub binary: Option<String>,
    /// `None` = written by phase 2 (loads as persistent without baseline).
    #[serde(default)]
    pub persistence: Option<PersistenceMeta>,
}

/// What [`read_meta`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaRead {
    Ok(BrowserMeta),
    Missing,
    Unreadable(String),
}

pub fn root(state_dir: &Path) -> PathBuf {
    state_dir.join(ROOT)
}

pub fn browser_dir(state_dir: &Path, uuid: &str) -> PathBuf {
    root(state_dir).join(uuid)
}

pub fn meta_path(dir: &Path) -> PathBuf {
    dir.join(META_FILE)
}

/// Chromium's `--user-data-dir` inside a browser directory.
pub fn profile_path(dir: &Path) -> PathBuf {
    dir.join(PROFILE_DIR)
}

/// Write `meta` to `dir/meta.json` atomically (temp file, `sync_all`,
/// rename, like `state::save`), creating `dir` with mode 0700 first.
pub fn write_meta(dir: &Path, meta: &BrowserMeta) -> io::Result<()> {
    create_private_dir(dir)?;
    let json = serde_json::to_vec_pretty(meta).map_err(io::Error::other)?;
    let tmp = dir.join(META_TMP);
    let written = fs::File::create(&tmp).and_then(|mut file| {
        file.write_all(&json)?;
        file.sync_all()
    });
    let result = written.and_then(|()| fs::rename(&tmp, meta_path(dir)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// `create_dir_all` with mode 0700 for every directory it creates.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Read `dir/meta.json`.
pub fn read_meta(dir: &Path) -> MetaRead {
    match fs::read(meta_path(dir)) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(meta) => MetaRead::Ok(meta),
            Err(err) => MetaRead::Unreadable(err.to_string()),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => MetaRead::Missing,
        Err(err) => MetaRead::Unreadable(err.to_string()),
    }
}

/// Entry names starting with this are trash: a directory renamed away to be
/// deleted, by its stop worker or by the next start-up sweep. The one prefix
/// for both roots.
pub const TRASH_PREFIX: &str = ".trash-";

fn is_trash(name: &str) -> bool {
    name.starts_with(TRASH_PREFIX)
}

/// One entry of [`ROOT`]: its directory name, its meta and the names of its
/// children (sorted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanEntry {
    pub name: String,
    pub meta: MetaRead,
    pub children: Vec<String>,
}

/// What [`scan`] found below a state directory, sorted by name.
///
/// `browsers` holds the directories of [`ROOT`], `old` the directory names of
/// [`OLD_ROOT`]. In both, `.trash-*` entries are listed like any other (and
/// whatever their file type): [`plan_sweep`] removes them,
/// [`plan_migration`] skips them. Other non-directories and names that are
/// not UTF-8 are not ours and are left out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Scan {
    pub browsers: Vec<ScanEntry>,
    pub old: Vec<String>,
}

/// Scan both roots of `state_dir`. A missing or unreadable root scans as
/// empty, so nothing is planned for it. A browser directory whose children
/// cannot be listed scans with no children.
pub fn scan(state_dir: &Path) -> Scan {
    let browsers = our_entries(&root(state_dir))
        .into_iter()
        .map(|(name, path)| ScanEntry {
            meta: read_meta(&path),
            children: child_names(&path),
            name,
        })
        .collect();
    let old = our_entries(&state_dir.join(OLD_ROOT))
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    Scan { browsers, old }
}

/// The directories and trash entries of `dir`, sorted by name.
fn our_entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            (is_dir || is_trash(&name)).then(|| (name, entry.path()))
        })
        .collect();
    found.sort();
    found
}

/// The child names of `dir`, sorted; empty if it cannot be listed.
fn child_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// One start-up deletion, with paths relative to the state directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SweepStep {
    /// Delete the tree (a `.trash-*` entry).
    RemoveTree(PathBuf),
    /// `rmdir`: fails harmlessly while the directory is not empty or gone.
    RemoveEmptyDir(PathBuf),
}

/// The start-up sweep over `scan`: every `.trash-*` entry of both roots is
/// removed, an empty browser directory and the old root are `rmdir`ed. No
/// other browser directory is touched, and `state.json` plays no part.
pub fn plan_sweep(scan: &Scan) -> Vec<SweepStep> {
    let mut steps = Vec::new();
    for entry in &scan.browsers {
        let path = Path::new(ROOT).join(&entry.name);
        if is_trash(&entry.name) {
            steps.push(SweepStep::RemoveTree(path));
        } else if entry.children.is_empty() {
            steps.push(SweepStep::RemoveEmptyDir(path));
        }
    }
    for name in scan.old.iter().filter(|name| is_trash(name)) {
        steps.push(SweepStep::RemoveTree(Path::new(OLD_ROOT).join(name)));
    }
    steps.push(SweepStep::RemoveEmptyDir(PathBuf::from(OLD_ROOT)));
    steps
}

/// A group as the migration and the link check see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRef {
    pub uuid: String,
    pub name: String,
    /// The browser uuid the group links, if any.
    pub browser: Option<String>,
}

/// One step of moving `browsers/<group-uuid>` into `browser-profiles/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationStep {
    /// Create the browser directory and its `meta.json`.
    CreateMeta(BrowserMeta),
    /// Link the group to the browser (one `state.json` write for all links).
    Link {
        group_uuid: String,
        browser_uuid: String,
    },
    /// `browsers/<old>` -> `browser-profiles/<browser_uuid>/profile`.
    Rename { old: String, browser_uuid: String },
}

/// Plan the migration of every non-trash directory of the old root, with or
/// without a group. Per old directory `d`: reuse the browser whose meta has
/// `migrated_from = d` and no `profile/` yet (a replay), else create one;
/// link `d`'s group if it exists and links no browser yet; rename. Steps come
/// in execution order: all `CreateMeta`, then all `Link`s, then all
/// `Rename`s. Nothing is deleted.
///
/// A replay target is a non-trash browser directory named after its meta's
/// uuid, so the `Rename` lands in the directory that holds that meta.
pub fn plan_migration(
    groups: &[GroupRef],
    scan: &Scan,
    new_uuid: &mut dyn FnMut() -> String,
) -> Vec<MigrationStep> {
    let mut metas = Vec::new();
    let mut links = Vec::new();
    let mut renames = Vec::new();
    for old in scan.old.iter().filter(|name| !is_trash(name)) {
        let group = groups.iter().find(|g| &g.uuid == old);
        let browser_uuid = match replay_target(scan, old) {
            Some(uuid) => uuid,
            None => {
                let uuid = new_uuid();
                metas.push(MigrationStep::CreateMeta(BrowserMeta {
                    uuid: uuid.clone(),
                    name: group.map_or_else(|| old.clone(), |g| g.name.clone()),
                    origin_group: group.map(|g| g.uuid.clone()),
                    migrated_from: Some(old.clone()),
                    binary: None,
                    persistence: None,
                }));
                uuid
            }
        };
        if let Some(group) = group.filter(|g| g.browser.is_none()) {
            links.push(MigrationStep::Link {
                group_uuid: group.uuid.clone(),
                browser_uuid: browser_uuid.clone(),
            });
        }
        renames.push(MigrationStep::Rename {
            old: old.clone(),
            browser_uuid,
        });
    }
    metas.extend(links);
    metas.extend(renames);
    metas
}

/// The uuid of the browser a crashed migration of `old` left behind: its
/// meta says `migrated_from = old` and it has no `profile/` yet.
fn replay_target(scan: &Scan, old: &str) -> Option<String> {
    scan.browsers.iter().find_map(|entry| {
        let MetaRead::Ok(meta) = &entry.meta else {
            return None;
        };
        let replay = !is_trash(&entry.name)
            && entry.name == meta.uuid
            && meta.migrated_from.as_deref() == Some(old)
            && !entry.children.iter().any(|c| c == PROFILE_DIR);
        replay.then(|| meta.uuid.clone())
    })
}

/// The uuids of groups whose `browser` names a browser directory that is
/// missing or has no readable meta; the app clears those links. Nothing is
/// deleted.
pub fn plan_links(groups: &[GroupRef], scan: &Scan) -> Vec<String> {
    groups
        .iter()
        .filter(|group| {
            group.browser.as_ref().is_some_and(|browser| {
                !scan
                    .browsers
                    .iter()
                    .any(|e| &e.name == browser && matches!(e.meta, MetaRead::Ok(_)))
            })
        })
        .map(|group| group.uuid.clone())
        .collect()
}

/// What a start of a linked browser does first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartStep {
    /// Spawn on the browser's `profile/` (fresh if there is none).
    Spawn,
    /// A migration rename that failed at start-up is still owed: move
    /// `browsers/<old>` into the browser first, and spawn only if that works.
    RenameFirst { old: String },
}

/// Decide [`StartStep`] for the browser `meta`, given whether its directory
/// has a `profile/` and whether `<state_dir>/browsers/<migrated_from>` still
/// exists. Spawning fresh while the old profile waits would cut it off from
/// its group for good, so the rename comes first.
pub fn start_step(meta: &BrowserMeta, has_profile: bool, old_exists: bool) -> StartStep {
    match &meta.migrated_from {
        Some(old) if !has_profile && old_exists => StartStep::RenameFirst { old: old.clone() },
        Some(_) | None => StartStep::Spawn,
    }
}

/// The browser's CDP endpoint, read from `DevToolsActivePort` in its profile.
///
/// Runtime state only — a port is meaningless across a browser restart, so
/// this is never persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpEndpoint {
    pub port: u16,
    pub browser_ws_path: String,
}

impl CdpEndpoint {
    /// The HTTP form consumers need: Playwright resolves the websocket URL by
    /// fetching `/json/version` from here.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

// lifecycle:begin
// Only exhaustive `match` decides in here: no `_` or bare-binding arm, no
// tuple match, no `matches!`, `if let`, `while let` or `let … else`.

/// How a browser persists, as `meta.json` records it. No `Default`: a new
/// browser is ephemeral because its creation says so.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PersistenceMeta {
    Ephemeral,
    Persistent {
        #[serde(default)]
        baseline: Baseline,
    },
    /// A kind written by a later version: never started, swept or rewritten.
    #[serde(other)]
    Unknown,
}

/// Whether a persistent browser has a saved baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Baseline {
    #[default]
    None,
    Saved,
}

/// Who a browser is. Holds no persistence, so it cannot disagree with the
/// [`BrowserModel`] variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub uuid: String,
    pub name: String,
    pub origin_group: Option<String>,
    pub migrated_from: Option<String>,
    pub binary: Option<String>,
    /// This app session's CDP port; never serialized.
    pub port: Option<u16>,
}

/// The only owner of one browser's runtime state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserModel {
    Ephemeral {
        id: Identity,
        life: EphemeralLife,
    },
    Persistent {
        id: Identity,
        baseline: Baseline,
        life: PersistentLife,
    },
}

/// An ephemeral browser has no `Stopped` state and never copies: stopping
/// one ends it, and "Save baseline" turns it into a persistent one first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EphemeralLife {
    Starting {
        token: Token,
    },
    Ready {
        token: Token,
        endpoint: CdpEndpoint,
    },
    /// Always disposes.
    Stopping {
        token: Token,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersistentLife {
    Stopped,
    Starting { token: Token },
    Ready { token: Token, endpoint: CdpEndpoint },
    Stopping { token: Token, then: AfterStop },
    Copying { op: CopyOp, then: AfterCopy },
}

/// What a copy does, run by [`swap_copy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOp {
    /// `profile/` → `baseline/`.
    SaveBaseline,
    /// `baseline/` → `profile/`.
    ResetToBaseline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterStop {
    Stay,
    Restart,
    Delete,
    Copy { op: CopyOp, then: AfterCopy },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterCopy {
    Restart,
    Stay,
    Delete,
}

/// What [`BrowserModel::load`] makes of a meta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Load {
    /// A stopped browser; `rewrite`: write its meta once (a phase-2 meta).
    Model { model: BrowserModel, rewrite: bool },
    /// No model: an ephemeral (swept) or `Unknown` (kept) browser.
    Skip,
}

impl BrowserModel {
    /// The model of a browser found on disk at start-up: always stopped.
    pub fn load(meta: BrowserMeta) -> Load {
        let BrowserMeta {
            uuid,
            name,
            origin_group,
            migrated_from,
            binary,
            persistence,
        } = meta;
        let id = Identity {
            uuid,
            name,
            origin_group,
            migrated_from,
            binary,
            port: None,
        };
        match persistence {
            None => Load::Model {
                model: BrowserModel::Persistent {
                    id,
                    baseline: Baseline::None,
                    life: PersistentLife::Stopped,
                },
                rewrite: true,
            },
            Some(persistence) => match persistence {
                PersistenceMeta::Persistent { baseline } => Load::Model {
                    model: BrowserModel::Persistent {
                        id,
                        baseline,
                        life: PersistentLife::Stopped,
                    },
                    rewrite: false,
                },
                PersistenceMeta::Ephemeral | PersistenceMeta::Unknown => Load::Skip,
            },
        }
    }

    pub fn id(&self) -> &Identity {
        match self {
            BrowserModel::Ephemeral { id, .. } | BrowserModel::Persistent { id, .. } => id,
        }
    }

    /// The `meta.json` to write: the identity without its port, persistence
    /// from the variant.
    pub fn meta(&self) -> BrowserMeta {
        let (id, persistence) = match self {
            BrowserModel::Ephemeral { id, .. } => (id, PersistenceMeta::Ephemeral),
            BrowserModel::Persistent { id, baseline, .. } => (
                id,
                PersistenceMeta::Persistent {
                    baseline: *baseline,
                },
            ),
        };
        BrowserMeta {
            uuid: id.uuid.clone(),
            name: id.name.clone(),
            origin_group: id.origin_group.clone(),
            migrated_from: id.migrated_from.clone(),
            binary: id.binary.clone(),
            persistence: Some(persistence),
        }
    }
}

// lifecycle:end

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kabelsalat-browsers-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn proc_with(name: &str, pid: u32, argv: &[&str]) -> PathBuf {
        let dir = temp_dir(name);
        add_proc(&dir, pid, argv);
        dir
    }

    fn add_proc(root: &Path, pid: u32, argv: &[&str]) {
        let p = root.join(pid.to_string());
        fs::create_dir_all(&p).unwrap();
        let mut bytes = Vec::new();
        for a in argv {
            bytes.extend_from_slice(a.as_bytes());
            bytes.push(0);
        }
        fs::write(p.join("cmdline"), bytes).unwrap();
    }

    #[test]
    fn tokens_never_repeat() {
        let mut src = TokenSource::new();
        let a = src.next();
        let b = src.next();
        let c = src.next();
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_ne!(a, c);
    }

    #[test]
    fn token_current_equal_is_true() {
        let mut src = TokenSource::new();
        let t = src.next();
        assert!(token_current(Some(t), t));
    }

    #[test]
    fn token_current_different_is_false() {
        let mut src = TokenSource::new();
        let a = src.next();
        let b = src.next();
        assert!(!token_current(Some(a), b));
    }

    #[test]
    fn token_current_without_browser_is_false() {
        let mut src = TokenSource::new();
        assert!(!token_current(None, src.next()));
    }

    #[test]
    fn lock_owner_other_host() {
        let root = proc_with("dead2", 42, &["chromium", "--user-data-dir=/p/a"]);
        let p = Path::new("/p/a");
        assert_eq!(lock_owner("other-42", "me", &root, &[p]), None);
    }

    #[test]
    fn lock_owner_dead_pid() {
        let root = temp_dir("dead");
        let p = Path::new("/p/a");
        assert_eq!(lock_owner("me-42", "me", &root, &[p]), None);
    }

    #[test]
    fn lock_owner_live_pid_other_profile() {
        let root = proc_with("other", 42, &["chromium", "--user-data-dir=/p/b"]);
        let p = Path::new("/p/a");
        assert_eq!(lock_owner("me-42", "me", &root, &[p]), None);
    }

    #[test]
    fn lock_owner_live_pid_current_path() {
        let root = proc_with("current", 42, &["chromium", "--user-data-dir=/p/a"]);
        let p = Path::new("/p/a");
        assert_eq!(lock_owner("me-42", "me", &root, &[p]), Some(42));
    }

    #[test]
    fn lock_owner_live_pid_pre_migration_path() {
        let root = proc_with("old", 42, &["chromium", "--user-data-dir=/p/old"]);
        let new = Path::new("/p/new");
        let old = Path::new("/p/old");
        assert_eq!(lock_owner("me-42", "me", &root, &[new, old]), Some(42));
    }

    #[test]
    fn lock_owner_prefix_only_does_not_match() {
        let root = proc_with("prefix", 42, &["chromium", "--user-data-dir=/p/a-longer"]);
        let p = Path::new("/p/a");
        assert_eq!(lock_owner("me-42", "me", &root, &[p]), None);
    }

    #[test]
    fn lock_owner_malformed_link() {
        let root = proc_with("malformed", 42, &["chromium", "--user-data-dir=/p/a"]);
        let p = Path::new("/p/a");
        assert_eq!(lock_owner("me42", "me", &root, &[p]), None);
        assert_eq!(lock_owner("me-x42", "me", &root, &[p]), None);
        assert_eq!(lock_owner("", "me", &root, &[p]), None);
    }

    #[test]
    fn lock_owner_hostname_with_dash() {
        let root = proc_with("dash", 7, &["chromium", "--user-data-dir=/p/a"]);
        let p = Path::new("/p/a");
        assert_eq!(lock_owner("my-host-7", "my-host", &root, &[p]), Some(7));
    }

    #[test]
    fn spawn_gate_done_is_now() {
        assert_eq!(spawn_gate(true), SpawnGate::Now);
    }

    #[test]
    fn spawn_gate_not_done_queues() {
        assert_eq!(spawn_gate(false), SpawnGate::Queue);
    }

    fn meta(uuid: &str, name: &str, origin: Option<&str>, from: Option<&str>) -> BrowserMeta {
        BrowserMeta {
            uuid: uuid.into(),
            name: name.into(),
            origin_group: origin.map(Into::into),
            migrated_from: from.map(Into::into),
            binary: None,
            persistence: None,
        }
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn paths_follow_the_layout() {
        let state = Path::new("/s");
        assert_eq!(root(state), PathBuf::from("/s/browser-profiles"));
        let dir = browser_dir(state, "u1");
        assert_eq!(dir, PathBuf::from("/s/browser-profiles/u1"));
        assert_eq!(
            meta_path(&dir),
            PathBuf::from("/s/browser-profiles/u1/meta.json")
        );
        assert_eq!(
            profile_path(&dir),
            PathBuf::from("/s/browser-profiles/u1/profile")
        );
        assert_eq!(OLD_ROOT, "browsers");
    }

    #[test]
    fn meta_round_trip() {
        let dir = browser_dir(&temp_dir("meta-round-trip"), "u1");
        let m = meta("u1", "work", Some("g1"), Some("g1"));
        write_meta(&dir, &m).unwrap();
        assert_eq!(read_meta(&dir), MetaRead::Ok(m));
    }

    #[test]
    fn meta_with_unknown_field_is_accepted() {
        let dir = temp_dir("meta-unknown-field");
        fs::write(
            meta_path(&dir),
            r#"{"uuid":"u1","name":"n","origin_group":null,"migrated_from":null,"shared_with":["g2"]}"#,
        )
        .unwrap();
        assert_eq!(read_meta(&dir), MetaRead::Ok(meta("u1", "n", None, None)));
    }

    fn meta_with(persistence: Option<PersistenceMeta>) -> BrowserMeta {
        BrowserMeta {
            binary: Some("chromium".into()),
            persistence,
            ..meta("u1", "n", Some("g1"), None)
        }
    }

    #[test]
    fn meta_round_trip_of_every_persistence_variant() {
        let dir = browser_dir(&temp_dir("meta-variants"), "u1");
        for persistence in [
            None,
            Some(PersistenceMeta::Ephemeral),
            Some(PersistenceMeta::Persistent {
                baseline: Baseline::None,
            }),
            Some(PersistenceMeta::Persistent {
                baseline: Baseline::Saved,
            }),
            Some(PersistenceMeta::Unknown),
        ] {
            let m = meta_with(persistence);
            write_meta(&dir, &m).unwrap();
            assert_eq!(read_meta(&dir), MetaRead::Ok(m));
        }
    }

    #[test]
    fn persistence_meta_json_forms() {
        let json = |p: &PersistenceMeta| serde_json::to_string(p).unwrap();
        assert_eq!(json(&PersistenceMeta::Ephemeral), r#"{"kind":"ephemeral"}"#);
        assert_eq!(
            json(&PersistenceMeta::Persistent {
                baseline: Baseline::Saved
            }),
            r#"{"kind":"persistent","baseline":"saved"}"#
        );
    }

    /// `meta.json` of a phase-2 meta plus `extra`, parsed by [`read_meta`].
    fn read_with(name: &str, extra: &str) -> MetaRead {
        let dir = temp_dir(name);
        fs::write(
            meta_path(&dir),
            format!(
                r#"{{"uuid":"u1","name":"n","origin_group":null,"migrated_from":null{extra}}}"#
            ),
        )
        .unwrap();
        read_meta(&dir)
    }

    #[test]
    fn persistent_meta_without_baseline_reads_as_none() {
        let MetaRead::Ok(m) = read_with(
            "meta-no-baseline",
            r#","persistence":{"kind":"persistent"}"#,
        ) else {
            panic!("unreadable");
        };
        assert_eq!(
            m.persistence,
            Some(PersistenceMeta::Persistent {
                baseline: Baseline::None
            })
        );
    }

    #[test]
    fn unknown_persistence_kind_reads_as_unknown() {
        for extra in [
            r#","persistence":{"kind":"shared"}"#,
            r#","persistence":{"kind":"shared","owners":["a"]}"#,
        ] {
            let MetaRead::Ok(m) = read_with("meta-unknown-kind", extra) else {
                panic!("unreadable: {extra}");
            };
            assert_eq!(m.persistence, Some(PersistenceMeta::Unknown), "{extra}");
        }
    }

    #[test]
    fn empty_persistence_or_unknown_baseline_is_unreadable() {
        for extra in [
            r#","persistence":{}"#,
            r#","persistence":{"kind":"persistent","baseline":"later"}"#,
        ] {
            assert!(
                matches!(read_with("meta-bad", extra), MetaRead::Unreadable(_)),
                "{extra}"
            );
        }
    }

    #[test]
    fn phase_two_meta_reads_without_binary_and_persistence() {
        for extra in ["", r#","binary":null,"persistence":null"#] {
            assert_eq!(
                read_with("meta-phase-2", extra),
                MetaRead::Ok(meta("u1", "n", None, None)),
                "{extra}"
            );
        }
    }

    #[test]
    fn read_meta_missing() {
        let dir = temp_dir("meta-missing");
        assert_eq!(read_meta(&dir), MetaRead::Missing);
    }

    #[test]
    fn read_meta_truncated_json_is_unreadable() {
        let dir = temp_dir("meta-truncated");
        fs::write(meta_path(&dir), r#"{"uuid":"u1","na"#).unwrap();
        assert!(matches!(read_meta(&dir), MetaRead::Unreadable(_)));
    }

    #[cfg(unix)]
    #[test]
    fn write_meta_creates_dir_0700_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = browser_dir(&temp_dir("meta-0700"), "u1");
        write_meta(&dir, &meta("u1", "n", None, None)).unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert_eq!(names_in(&dir), vec!["meta.json".to_string()]);
    }

    #[test]
    fn scan_without_roots_is_empty() {
        let state = temp_dir("scan-none");
        assert_eq!(scan(&state), Scan::default());
    }

    #[test]
    fn scan_reads_both_roots_sorted() {
        let state = temp_dir("scan-both");
        let b = browser_dir(&state, "b2");
        write_meta(&b, &meta("b2", "n", None, None)).unwrap();
        fs::create_dir(profile_path(&b)).unwrap();
        fs::create_dir_all(browser_dir(&state, "b1")).unwrap();
        fs::create_dir_all(browser_dir(&state, ".trash-b3-1-0")).unwrap();
        fs::write(root(&state).join("stray-file"), "x").unwrap();
        let old = state.join(OLD_ROOT);
        fs::create_dir_all(old.join("g2")).unwrap();
        fs::create_dir_all(old.join("g1")).unwrap();
        fs::create_dir_all(old.join(".trash-g0-1-0")).unwrap();
        fs::write(old.join("stray-file"), "x").unwrap();

        let got = scan(&state);
        assert_eq!(
            got.browsers,
            vec![
                ScanEntry {
                    name: ".trash-b3-1-0".into(),
                    meta: MetaRead::Missing,
                    children: vec![],
                },
                ScanEntry {
                    name: "b1".into(),
                    meta: MetaRead::Missing,
                    children: vec![],
                },
                ScanEntry {
                    name: "b2".into(),
                    meta: MetaRead::Ok(meta("b2", "n", None, None)),
                    children: vec!["meta.json".into(), "profile".into()],
                },
            ]
        );
        assert_eq!(got.old, vec![".trash-g0-1-0", "g1", "g2"]);
    }

    #[test]
    fn scan_entry_with_unreadable_meta() {
        let state = temp_dir("scan-unreadable");
        let b = browser_dir(&state, "b1");
        fs::create_dir_all(&b).unwrap();
        fs::write(meta_path(&b), "{").unwrap();
        let got = scan(&state);
        assert_eq!(got.browsers.len(), 1);
        assert!(matches!(got.browsers[0].meta, MetaRead::Unreadable(_)));
        assert_eq!(got.browsers[0].children, vec!["meta.json".to_string()]);
        assert!(got.old.is_empty());
    }

    fn entry(name: &str, meta: MetaRead, children: &[&str]) -> ScanEntry {
        ScanEntry {
            name: name.into(),
            meta,
            children: children.iter().map(|c| c.to_string()).collect(),
        }
    }

    fn old_root_rmdir() -> SweepStep {
        SweepStep::RemoveEmptyDir(PathBuf::from("browsers"))
    }

    #[test]
    fn sweep_removes_trash_with_baseline() {
        let scan = Scan {
            browsers: vec![entry(
                ".trash-b1-1-0",
                MetaRead::Ok(meta("b1", "n", None, None)),
                &["baseline", "meta.json", "profile"],
            )],
            old: vec![],
        };
        assert_eq!(
            plan_sweep(&scan),
            vec![
                SweepStep::RemoveTree(PathBuf::from("browser-profiles/.trash-b1-1-0")),
                old_root_rmdir(),
            ]
        );
    }

    #[test]
    fn sweep_removes_trash_in_old_root() {
        let scan = Scan {
            browsers: vec![],
            old: vec![".trash-g1-1-0".into(), "g2".into()],
        };
        assert_eq!(
            plan_sweep(&scan),
            vec![
                SweepStep::RemoveTree(PathBuf::from("browsers/.trash-g1-1-0")),
                old_root_rmdir(),
            ]
        );
    }

    #[test]
    fn sweep_removes_empty_browser_dir() {
        let scan = Scan {
            browsers: vec![entry("b1", MetaRead::Missing, &[])],
            old: vec![],
        };
        assert_eq!(
            plan_sweep(&scan),
            vec![
                SweepStep::RemoveEmptyDir(PathBuf::from("browser-profiles/b1")),
                old_root_rmdir(),
            ]
        );
    }

    #[test]
    fn sweep_keeps_dir_without_meta_but_with_children() {
        let scan = Scan {
            browsers: vec![
                entry("b1", MetaRead::Missing, &["profile"]),
                entry("b2", MetaRead::Unreadable("eof".into()), &["meta.json"]),
            ],
            old: vec![],
        };
        assert_eq!(plan_sweep(&scan), vec![old_root_rmdir()]);
    }

    #[test]
    fn sweep_keeps_dir_with_meta() {
        let scan = Scan {
            browsers: vec![entry(
                "b1",
                MetaRead::Ok(meta("b1", "n", None, None)),
                &["meta.json", "profile"],
            )],
            old: vec![],
        };
        assert_eq!(plan_sweep(&scan), vec![old_root_rmdir()]);
    }

    fn group(uuid: &str, name: &str, browser: Option<&str>) -> GroupRef {
        GroupRef {
            uuid: uuid.into(),
            name: name.into(),
            browser: browser.map(Into::into),
        }
    }

    /// Plans with a uuid source handing out `n1`, `n2`, ...
    fn migrate(groups: &[GroupRef], scan: &Scan) -> Vec<MigrationStep> {
        let mut n = 0;
        let mut next = || {
            n += 1;
            format!("n{n}")
        };
        plan_migration(groups, scan, &mut next)
    }

    fn link(group_uuid: &str, browser_uuid: &str) -> MigrationStep {
        MigrationStep::Link {
            group_uuid: group_uuid.into(),
            browser_uuid: browser_uuid.into(),
        }
    }

    fn rename(old: &str, browser_uuid: &str) -> MigrationStep {
        MigrationStep::Rename {
            old: old.into(),
            browser_uuid: browser_uuid.into(),
        }
    }

    #[test]
    fn migration_fresh_install_has_no_steps() {
        let groups = [group("g1", "work", None)];
        assert_eq!(migrate(&groups, &Scan::default()), vec![]);
    }

    #[test]
    fn migration_old_dir_with_its_group() {
        let groups = [group("g1", "work", None)];
        let scan = Scan {
            browsers: vec![],
            old: vec!["g1".into()],
        };
        assert_eq!(
            migrate(&groups, &scan),
            vec![
                MigrationStep::CreateMeta(meta("n1", "work", Some("g1"), Some("g1"))),
                link("g1", "n1"),
                rename("g1", "n1"),
            ]
        );
    }

    #[test]
    fn migration_old_dir_without_group() {
        let groups = [group("g1", "work", None)];
        let scan = Scan {
            browsers: vec![],
            old: vec!["x9".into()],
        };
        assert_eq!(
            migrate(&groups, &scan),
            vec![
                MigrationStep::CreateMeta(meta("n1", "x9", None, Some("x9"))),
                rename("x9", "n1"),
            ]
        );
    }

    #[test]
    fn migration_ignores_trash_in_old_root() {
        let groups = [group("g1", "work", None)];
        let scan = Scan {
            browsers: vec![],
            old: vec![".trash-g1-1-0".into()],
        };
        assert_eq!(migrate(&groups, &scan), vec![]);
    }

    #[test]
    fn migration_replay_after_create_meta_reuses_the_meta() {
        let groups = [group("g1", "work", None)];
        let scan = Scan {
            browsers: vec![entry(
                "n0",
                MetaRead::Ok(meta("n0", "work", Some("g1"), Some("g1"))),
                &["meta.json"],
            )],
            old: vec!["g1".into()],
        };
        assert_eq!(
            migrate(&groups, &scan),
            vec![link("g1", "n0"), rename("g1", "n0")]
        );
    }

    #[test]
    fn migration_replay_after_state_write_only_renames() {
        let groups = [group("g1", "work", Some("n0"))];
        let scan = Scan {
            browsers: vec![entry(
                "n0",
                MetaRead::Ok(meta("n0", "work", Some("g1"), Some("g1"))),
                &["meta.json"],
            )],
            old: vec!["g1".into()],
        };
        assert_eq!(migrate(&groups, &scan), vec![rename("g1", "n0")]);
    }

    #[test]
    fn migration_already_migrated_has_no_steps() {
        let groups = [group("g1", "work", Some("n0"))];
        let scan = Scan {
            browsers: vec![entry(
                "n0",
                MetaRead::Ok(meta("n0", "work", Some("g1"), Some("g1"))),
                &["meta.json", "profile"],
            )],
            old: vec![],
        };
        assert_eq!(migrate(&groups, &scan), vec![]);
    }

    #[test]
    fn migration_group_linked_elsewhere_is_not_relinked() {
        let groups = [group("g1", "work", Some("other"))];
        let scan = Scan {
            browsers: vec![],
            old: vec!["g1".into()],
        };
        assert_eq!(
            migrate(&groups, &scan),
            vec![
                MigrationStep::CreateMeta(meta("n1", "work", Some("g1"), Some("g1"))),
                rename("g1", "n1"),
            ]
        );
    }

    #[test]
    fn migration_after_downgrade_creates_a_further_browser() {
        // The earlier migration's browser already has its profile/; the older
        // binary started a fresh browsers/g1 and dropped the link.
        let groups = [group("g1", "work", None)];
        let scan = Scan {
            browsers: vec![entry(
                "n0",
                MetaRead::Ok(meta("n0", "work", Some("g1"), Some("g1"))),
                &["meta.json", "profile"],
            )],
            old: vec!["g1".into()],
        };
        assert_eq!(
            migrate(&groups, &scan),
            vec![
                MigrationStep::CreateMeta(meta("n1", "work", Some("g1"), Some("g1"))),
                link("g1", "n1"),
                rename("g1", "n1"),
            ]
        );
    }

    #[test]
    fn migration_never_targets_trash_in_the_new_root() {
        let groups = [group("g1", "work", None)];
        let scan = Scan {
            browsers: vec![entry(
                ".trash-n0-1-0",
                MetaRead::Ok(meta("n0", "work", Some("g1"), Some("g1"))),
                &["meta.json"],
            )],
            old: vec!["g1".into()],
        };
        assert_eq!(
            migrate(&groups, &scan),
            vec![
                MigrationStep::CreateMeta(meta("n1", "work", Some("g1"), Some("g1"))),
                link("g1", "n1"),
                rename("g1", "n1"),
            ]
        );
    }

    #[test]
    fn migration_orders_steps_for_execution() {
        let groups = [group("g1", "a", None), group("g2", "b", None)];
        let scan = Scan {
            browsers: vec![],
            old: vec!["g1".into(), "g2".into()],
        };
        assert_eq!(
            migrate(&groups, &scan),
            vec![
                MigrationStep::CreateMeta(meta("n1", "a", Some("g1"), Some("g1"))),
                MigrationStep::CreateMeta(meta("n2", "b", Some("g2"), Some("g2"))),
                link("g1", "n1"),
                link("g2", "n2"),
                rename("g1", "n1"),
                rename("g2", "n2"),
            ]
        );
    }

    #[test]
    fn links_to_a_missing_directory_are_cleared() {
        let groups = [group("g1", "a", Some("gone")), group("g2", "b", None)];
        let scan = Scan {
            browsers: vec![entry(
                "b1",
                MetaRead::Ok(meta("b1", "n", None, None)),
                &["meta.json"],
            )],
            old: vec![],
        };
        assert_eq!(plan_links(&groups, &scan), vec!["g1".to_string()]);
    }

    #[test]
    fn links_to_a_directory_without_readable_meta_are_cleared() {
        let groups = [group("g1", "a", Some("b1")), group("g2", "b", Some("b2"))];
        let scan = Scan {
            browsers: vec![
                entry("b1", MetaRead::Unreadable("eof".into()), &["meta.json"]),
                entry("b2", MetaRead::Missing, &["profile"]),
            ],
            old: vec![],
        };
        assert_eq!(
            plan_links(&groups, &scan),
            vec!["g1".to_string(), "g2".to_string()]
        );
    }

    #[test]
    fn healthy_link_is_kept() {
        let groups = [group("g1", "a", Some("b1"))];
        let scan = Scan {
            browsers: vec![entry(
                "b1",
                MetaRead::Ok(meta("b1", "n", None, None)),
                &["meta.json", "profile"],
            )],
            old: vec![],
        };
        assert_eq!(plan_links(&groups, &scan), Vec::<String>::new());
    }

    #[test]
    fn start_step_with_a_profile_spawns() {
        let m = meta("u", "n", Some("g"), Some("g"));
        assert_eq!(start_step(&m, true, true), StartStep::Spawn);
    }

    #[test]
    fn start_step_without_profile_and_old_dir_gone_spawns_fresh() {
        let m = meta("u", "n", Some("g"), Some("g"));
        assert_eq!(start_step(&m, false, false), StartStep::Spawn);
    }

    #[test]
    fn start_step_without_profile_and_old_dir_present_renames_first() {
        let m = meta("u", "n", Some("g"), Some("g"));
        assert_eq!(
            start_step(&m, false, true),
            StartStep::RenameFirst {
                old: "g".to_string()
            }
        );
    }

    #[test]
    fn start_step_of_a_browser_never_migrated_spawns() {
        let m = meta("u", "n", Some("g"), None);
        assert_eq!(start_step(&m, false, true), StartStep::Spawn);
    }

    // --- phase 3: model ----------------------------------------------------

    fn identity() -> Identity {
        Identity {
            uuid: "u1".into(),
            name: "n".into(),
            origin_group: Some("g1".into()),
            migrated_from: None,
            binary: Some("chromium".into()),
            port: None,
        }
    }

    fn stopped(baseline: Baseline) -> BrowserModel {
        BrowserModel::Persistent {
            id: identity(),
            baseline,
            life: PersistentLife::Stopped,
        }
    }

    #[test]
    fn load_of_a_phase_two_meta_is_a_stopped_persistent_browser_to_rewrite() {
        assert_eq!(
            BrowserModel::load(meta_with(None)),
            Load::Model {
                model: stopped(Baseline::None),
                rewrite: true,
            }
        );
    }

    #[test]
    fn load_of_a_persistent_meta_keeps_its_baseline() {
        for baseline in [Baseline::None, Baseline::Saved] {
            assert_eq!(
                BrowserModel::load(meta_with(Some(PersistenceMeta::Persistent { baseline }))),
                Load::Model {
                    model: stopped(baseline),
                    rewrite: false,
                }
            );
        }
    }

    #[test]
    fn load_skips_ephemeral_and_unknown_metas() {
        for persistence in [PersistenceMeta::Ephemeral, PersistenceMeta::Unknown] {
            assert_eq!(BrowserModel::load(meta_with(Some(persistence))), Load::Skip);
        }
    }

    #[test]
    fn meta_of_every_model_kind_carries_its_persistence_and_no_port() {
        let mut tokens = TokenSource::new();
        let endpoint = CdpEndpoint {
            port: 9222,
            browser_ws_path: "/devtools/browser/x".into(),
        };
        let with_port = Identity {
            port: Some(9222),
            ..identity()
        };
        let ephemeral = BrowserModel::Ephemeral {
            id: with_port.clone(),
            life: EphemeralLife::Ready {
                token: tokens.next(),
                endpoint: endpoint.clone(),
            },
        };
        assert_eq!(
            ephemeral.meta(),
            meta_with(Some(PersistenceMeta::Ephemeral))
        );
        assert_eq!(ephemeral.id(), &with_port);
        for baseline in [Baseline::None, Baseline::Saved] {
            let persistent = BrowserModel::Persistent {
                id: with_port.clone(),
                baseline,
                life: PersistentLife::Copying {
                    op: CopyOp::SaveBaseline,
                    then: AfterCopy::Restart,
                },
            };
            assert_eq!(
                persistent.meta(),
                meta_with(Some(PersistenceMeta::Persistent { baseline }))
            );
            assert_eq!(persistent.id(), &with_port);
        }
    }

    #[test]
    fn a_loaded_model_writes_back_the_meta_it_came_from() {
        let m = meta_with(Some(PersistenceMeta::Persistent {
            baseline: Baseline::Saved,
        }));
        let Load::Model { model, .. } = BrowserModel::load(m.clone()) else {
            panic!("skipped");
        };
        assert_eq!(model.meta(), m);
    }
}
