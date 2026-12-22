//! Pure logic of the persistent browser profiles: incarnation tokens, the
//! SingletonLock owner check and the spawn gate; the disk layout of
//! `<state_dir>/browser-profiles/` (`meta.json`, the scan) with its start-up
//! plans (sweep, migration, links, the models to load) and the start step of
//! one browser; the `BrowserModel` state machine (`step`, `commit`) with its
//! menus, confirmations and notices; the profile copy (`copy_profile`,
//! `swap_copy`); and the `lifecycle_violations` source check. No GTK, no
//! signals, no threads; file I/O happens only below a directory the caller
//! passes in.
#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants,
    clippy::wildcard_in_or_patterns
)]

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

fn meta_path(dir: &Path) -> PathBuf {
    dir.join(META_FILE)
}

/// Chromium's `--user-data-dir` inside a browser directory.
pub fn profile_path(dir: &Path) -> PathBuf {
    dir.join(PROFILE_DIR)
}

/// `profile.old` in a browser directory: where [`swap_copy`] sets the
/// profile aside while a reset copies the baseline over it. A start
/// ([`start_step`]) and the start-up sweep rename it back to `profile/` when
/// that is missing; otherwise the sweep removes it.
pub fn profile_old_path(dir: &Path) -> PathBuf {
    dir.join(format!("{PROFILE_DIR}{OLD_SUFFIX}"))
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
    /// Delete the tree: a `.trash-*` entry, or a [`Leftover`] inside a
    /// browser directory.
    RemoveTree(PathBuf),
    /// `rmdir`: fails harmlessly while the directory is not empty or gone.
    RemoveEmptyDir(PathBuf),
    /// Move `<target>.old` back to `<target>` inside one browser directory.
    Rename { from: PathBuf, to: PathBuf },
    /// Delete a whole browser directory whose meta says `Ephemeral`; the
    /// executor re-reads the meta and refuses anything else.
    RemoveEphemeral(PathBuf),
}

/// A name inside a browser directory that the sweep may clean up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leftover {
    /// The temp file of `write_meta`: never the only version. Planned also
    /// where there is no readable `meta.json`.
    MetaTemp,
    /// `<target>.tmp` of a copy: never the only version.
    CopyTemp,
    /// `<target>.old` of a copy: removable only while `target` exists.
    Old { target: &'static str },
}

/// Which [`Leftover`] `name` is, if any.
pub fn leftover(name: &str) -> Option<Leftover> {
    if name == META_TMP {
        return Some(Leftover::MetaTemp);
    }
    [BASELINE_DIR, PROFILE_DIR].into_iter().find_map(|target| {
        let suffix = name.strip_prefix(target)?;
        if suffix == TMP_SUFFIX {
            Some(Leftover::CopyTemp)
        } else if suffix == OLD_SUFFIX {
            Some(Leftover::Old { target })
        } else {
            None
        }
    })
}

// sdlint: implements StartupMaintenance
/// The start-up sweep over `scan`. Every `.trash-*` entry of both roots is
/// removed, an empty browser directory (or one holding nothing but a
/// `write_meta` temp file) and the old root are `rmdir`ed. A browser whose
/// meta is `Ephemeral` is removed whole; one that loads as persistent has its
/// interrupted copies cleaned (`.tmp` removed, a `.old` renamed back when its
/// target is missing, else removed). A browser with an `Unknown`, unreadable
/// or missing meta, or one naming another uuid than its directory, is not
/// touched. `state.json` plays no part.
pub fn plan_sweep(scan: &Scan) -> Vec<SweepStep> {
    let mut steps = Vec::new();
    for entry in &scan.browsers {
        let path = Path::new(ROOT).join(&entry.name);
        if is_trash(&entry.name) {
            steps.push(SweepStep::RemoveTree(path));
        } else if entry.children.is_empty() {
            steps.push(SweepStep::RemoveEmptyDir(path));
        } else if entry.children == [META_TMP] {
            steps.push(SweepStep::RemoveTree(path.join(META_TMP)));
            steps.push(SweepStep::RemoveEmptyDir(path));
        } else if let MetaRead::Ok(meta) = &entry.meta
            && meta.uuid == entry.name
        {
            // A meta naming another uuid is left alone, as `startup_models`
            // reports it.
            match &meta.persistence {
                Some(PersistenceMeta::Ephemeral) => {
                    steps.push(SweepStep::RemoveEphemeral(path));
                }
                None | Some(PersistenceMeta::Persistent { .. }) => {
                    sweep_copies(&path, &entry.children, &mut steps);
                }
                Some(PersistenceMeta::Unknown) => {}
            }
        }
    }
    for name in scan.old.iter().filter(|name| is_trash(name)) {
        steps.push(SweepStep::RemoveTree(Path::new(OLD_ROOT).join(name)));
    }
    steps.push(SweepStep::RemoveEmptyDir(PathBuf::from(OLD_ROOT)));
    steps
}

/// The cleanup of interrupted copies in the browser directory `path` (whose
/// children are `children`): per target, the `.tmp` goes, then a `.old` is
/// renamed back if the target is missing (the old version wins) or removed.
fn sweep_copies(path: &Path, children: &[String], steps: &mut Vec<SweepStep>) {
    let has = |name: &str| children.iter().any(|c| c == name);
    for target in [BASELINE_DIR, PROFILE_DIR] {
        let tmp = format!("{target}{TMP_SUFFIX}");
        let old = format!("{target}{OLD_SUFFIX}");
        if has(&tmp) {
            steps.push(SweepStep::RemoveTree(path.join(tmp)));
        }
        if has(&old) {
            if has(target) {
                steps.push(SweepStep::RemoveTree(path.join(old)));
            } else {
                steps.push(SweepStep::Rename {
                    from: path.join(old),
                    to: path.join(target),
                });
            }
        }
    }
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

/// The uuids of groups whose `browser` names a browser that yields no model
/// (`yields_model`): its directory is missing or trash, its meta
/// unreadable or naming another uuid, or [`BrowserModel::load`] skips it
/// (`Ephemeral`, `Unknown`). Several groups may link the same browser (a
/// shared home); those links are all kept. The app clears the links
/// returned. Nothing is deleted.
pub fn plan_links(groups: &[GroupRef], scan: &Scan) -> Vec<String> {
    groups
        .iter()
        .zip(kept_links(groups, scan))
        .filter(|(group, kept)| group.browser.is_some() && kept.is_none())
        .map(|(group, _)| group.uuid.clone())
        .collect()
}

/// Per group of `groups`, the link it keeps: its `browser` if that yields a
/// model in `scan`, whether or not another group links it too.
fn kept_links(groups: &[GroupRef], scan: &Scan) -> Vec<Option<String>> {
    groups
        .iter()
        .map(|group| {
            group.browser.clone().filter(|browser| {
                scan.browsers
                    .iter()
                    .any(|entry| &entry.name == browser && yields_model(entry))
            })
        })
        .collect()
}

/// Whether the scanned browser directory `entry` yields a model at start-up:
/// it is not trash, its meta is readable, names the directory's uuid, and
/// [`BrowserModel::load`] makes a model of it. Pure.
fn yields_model(entry: &ScanEntry) -> bool {
    match &entry.meta {
        MetaRead::Ok(meta) => {
            let loads = match BrowserModel::load(meta.clone()) {
                Load::Model { .. } => true,
                Load::Skip => false,
            };
            loads && meta.uuid == entry.name && !is_trash(&entry.name)
        }
        MetaRead::Missing | MetaRead::Unreadable(_) => false,
    }
}

/// What a start of a linked browser does first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartStep {
    /// Spawn on the browser's `profile/` (fresh if there is none).
    Spawn,
    /// `profile.old` is there without `profile/`: a copy set the profile
    /// aside and could not put it back. Rename `profile.old` back to
    /// `profile/` first, and spawn only if that works; a fresh `profile/`
    /// next to it would make the sweep or a reset delete the only real copy.
    RestoreOld,
    /// A migration rename that failed at start-up is still owed: move
    /// `browsers/<old>` into the browser first, and spawn only if that works.
    RenameFirst { old: String },
}

/// What a start finds on disk, for [`start_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartFacts {
    /// `<browser>/profile` exists.
    pub profile: bool,
    /// `<browser>/profile.old` exists.
    pub profile_old: bool,
    /// `<state_dir>/browsers/<migrated_from>` exists.
    pub old_dir: bool,
}

/// Decide [`StartStep`] for a browser migrated from `migrated_from` (its
/// meta's field; `None` also for a missing or unreadable meta), given what
/// is on disk. With `profile/` present it spawns. Without it, a
/// `profile.old` is restored first; that wins over an owed migration rename,
/// whose old directory then stays where it is (the restored profile is the
/// browser's own, and restoring deletes nothing). Otherwise an owed
/// migration rename comes first, since spawning fresh while the old profile
/// waits would cut it off from its group for good.
pub fn start_step(migrated_from: Option<&str>, facts: StartFacts) -> StartStep {
    if facts.profile {
        return StartStep::Spawn;
    }
    if facts.profile_old {
        return StartStep::RestoreOld;
    }
    match migrated_from {
        Some(old) if facts.old_dir => StartStep::RenameFirst {
            old: old.to_string(),
        },
        Some(_) | None => StartStep::Spawn,
    }
}

/// `migrated_from` as read from a `meta.json`, if it may be joined below
/// [`OLD_ROOT`]: exactly one normal path component, and not a trash name.
/// Anything else (`..`, `a/b`, an empty name, `.`) counts as no migration.
/// Pure.
pub fn valid_old_name(migrated_from: Option<&str>) -> Option<&str> {
    let name = migrated_from?;
    let mut components = Path::new(name).components();
    let one_normal = match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(first)), None) => first == name,
        _ => false,
    };
    (one_normal && !is_trash(name)).then_some(name)
}

/// The old directory `browsers/<d>` (relative to the state directory) that
/// a "Delete completely" of the browser with meta `meta` also removes: its
/// migration rename is still owed — `migrated_from = d` is valid
/// ([`valid_old_name`]), the browser directory has no `profile/`
/// (`profile` false) and `old_dir_exists(d)`. That directory is the
/// browser's profile; left behind, the next start would migrate it into a
/// browser again. Pure.
pub fn owed_old_dir(
    meta: &MetaRead,
    profile: bool,
    old_dir_exists: impl Fn(&str) -> bool,
) -> Option<PathBuf> {
    let migrated_from = match meta {
        MetaRead::Ok(meta) => meta.migrated_from.as_deref(),
        MetaRead::Missing | MetaRead::Unreadable(_) => None,
    };
    let old = valid_old_name(migrated_from)?;
    (!profile && old_dir_exists(old)).then(|| Path::new(OLD_ROOT).join(old))
}

/// What the user is told when the directory `dir` of the browser with meta
/// `meta` could not be moved aside for removal (`error`): `None` unless the
/// meta loads as a persistent browser, which would come back at the next
/// start. An ephemeral browser's directory is the next start's sweep's.
/// Pure.
pub fn delete_failure_notice(meta: &MetaRead, dir: &Path, error: &str) -> Option<String> {
    let persistent = match meta {
        MetaRead::Ok(meta) => match BrowserModel::load(meta.clone()) {
            Load::Model { .. } => true,
            Load::Skip => false,
        },
        MetaRead::Missing | MetaRead::Unreadable(_) => false,
    };
    persistent.then(|| {
        format!(
            "The browser could not be deleted: its directory {} could not be moved \
             aside ({error}). It is still on disk and comes back at the next start; \
             remove that directory by hand to delete it.",
            dir.display()
        )
    })
}

/// The text for a migration rename of `old` to `target` that failed with
/// `error`: it names both paths and how to fix it by hand, since a rename
/// across file systems fails at every start again. Pure.
pub fn migration_failure_text(old: &Path, target: &Path, error: &str) -> String {
    format!(
        "{} could not be moved to {} ({error}). Nothing was deleted, and the browser \
         does not start until it is there: move that directory there by hand (for \
         example with `mv`, which also works across file systems) and start the \
         browser again.",
        old.display(),
        target.display()
    )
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
// Only exhaustive `match` decides in here, also on a bool: no `if`, no `_`
// or bare-binding arm, no tuple match, no `matches!`, `if let`, `while let`,
// let-chain or `let … else`.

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

// sdlint: implements BrowserLifecycle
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

/// What happens to a browser: a user action, or a report from a process,
/// the CDP poll or a copy worker. A token event applies only when its token
/// is the current variant's; otherwise [`BrowserModel::step`] ignores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Start,
    /// The spawn worked, with the `BROWSER_CANDIDATES` name it used.
    Spawned {
        token: Token,
        binary: String,
    },
    SpawnFailed {
        token: Token,
        error: String,
    },
    CdpReady {
        token: Token,
        endpoint: CdpEndpoint,
    },
    /// No CDP endpoint within the poll's time.
    CdpTimeout {
        token: Token,
    },
    /// Chromium exited on its own.
    Died {
        token: Token,
    },
    /// A stop the model asked for is complete.
    Stopped {
        token: Token,
    },
    CopyDone {
        result: Result<(), CopyError>,
    },
    Close,
    SaveBaseline,
    ResetToBaseline,
    Delete,
    /// The browser's origin group is gone; `keep`: a remaining group uses
    /// the browser (as its home or its selection), so it only loses its
    /// origin.
    OriginRemoved {
        keep: bool,
    },
    /// The user renamed the browser; the app has checked `name` with
    /// [`check_name`].
    Rename {
        name: String,
    },
}

/// What the app does for a step, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Launch Chromium as incarnation `token`; `port: None` lets it pick one.
    Spawn {
        token: Token,
        port: Option<u16>,
        binary: Option<String>,
    },
    Stop {
        token: Token,
    },
    /// Run [`swap_copy`] on a worker; it reports [`Event::CopyDone`].
    Copy(CopyOp),
    /// Remove the whole browser directory.
    RemoveDir,
    /// Write [`BrowserModel::meta`] to `meta.json`.
    WriteMeta,
    PublishEndpoint,
    /// Idempotent: also emitted when nothing was published.
    UnpublishEndpoint,
    Notice(Notice),
}

/// Something the user is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    SpawnFailed(String),
    CdpTimeout,
    CopyFailed {
        op: CopyOp,
        error: String,
    },
    /// The pinned binary was missing; logins saved with `from` are gone.
    BinaryChanged {
        from: String,
        to: String,
    },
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

    /// A new ephemeral browser, starting: [WriteMeta, Spawn].
    pub fn create(id: Identity, tokens: &mut TokenSource) -> (BrowserModel, Vec<Effect>) {
        let token = tokens.next();
        let spawn = spawn_effect(token, &id);
        (
            BrowserModel::Ephemeral {
                id,
                life: EphemeralLife::Starting { token },
            },
            vec![Effect::WriteMeta, spawn],
        )
    }

    /// One transition of the spec's tables; `None`: the browser is gone. A
    /// token event whose token is not the current variant's changes nothing.
    pub fn step(self, event: Event, tokens: &mut TokenSource) -> Step {
        let current = match event.token() {
            Some(token) => self.token() == Some(token),
            None => true,
        };
        match current {
            true => {}
            false => return unchanged(self),
        }
        match event {
            Event::Start => self.on_start(tokens),
            Event::Spawned { binary, .. } => self.on_spawned(binary),
            Event::SpawnFailed { error, .. } => self.on_spawn_failed(error),
            Event::CdpReady { endpoint, .. } => self.on_cdp_ready(endpoint),
            Event::CdpTimeout { .. } => self.on_cdp_timeout(),
            Event::Died { .. } => self.on_died(),
            Event::Stopped { .. } => self.on_stopped(tokens),
            Event::CopyDone { result } => self.on_copy_done(result, tokens),
            Event::Close => self.on_close(),
            Event::SaveBaseline => self.on_save_baseline(),
            Event::ResetToBaseline => self.on_reset_to_baseline(),
            Event::Delete => self.on_delete(),
            Event::OriginRemoved { keep } => match keep {
                false => self.on_origin_removed(),
                true => self.on_origin_kept(),
            },
            Event::Rename { name } => self.on_rename(name),
        }
    }

    /// The token of the current incarnation; none while stopped or copying.
    pub fn token(&self) -> Option<Token> {
        match self {
            BrowserModel::Ephemeral { life, .. } => match life {
                EphemeralLife::Starting { token }
                | EphemeralLife::Ready { token, .. }
                | EphemeralLife::Stopping { token } => Some(*token),
            },
            BrowserModel::Persistent { life, .. } => match life {
                PersistentLife::Starting { token }
                | PersistentLife::Ready { token, .. }
                | PersistentLife::Stopping { token, .. } => Some(*token),
                PersistentLife::Stopped | PersistentLife::Copying { .. } => None,
            },
        }
    }

    fn on_start(self, tokens: &mut TokenSource) -> Step {
        match self {
            BrowserModel::Ephemeral { id, life } => ephemeral(id, life, Vec::new()),
            BrowserModel::Persistent { id, baseline, life } => match life {
                PersistentLife::Stopped => start(id, baseline, tokens, Vec::new()),
                PersistentLife::Stopping { token, then } => {
                    let then = match then {
                        AfterStop::Stay => AfterStop::Restart,
                        AfterStop::Copy { op, then } => AfterStop::Copy {
                            op,
                            then: restart_if_stay(then),
                        },
                        then @ (AfterStop::Restart | AfterStop::Delete) => then,
                    };
                    persistent(
                        id,
                        baseline,
                        PersistentLife::Stopping { token, then },
                        Vec::new(),
                    )
                }
                PersistentLife::Copying { op, then } => {
                    let then = restart_if_stay(then);
                    persistent(
                        id,
                        baseline,
                        PersistentLife::Copying { op, then },
                        Vec::new(),
                    )
                }
                life @ (PersistentLife::Starting { .. } | PersistentLife::Ready { .. }) => {
                    persistent(id, baseline, life, Vec::new())
                }
            },
        }
    }

    fn on_spawned(self, binary: String) -> Step {
        match self {
            BrowserModel::Ephemeral { mut id, life } => match life {
                EphemeralLife::Starting { token } => {
                    let effects = record_binary(&mut id, binary);
                    ephemeral(id, EphemeralLife::Starting { token }, effects)
                }
                life @ (EphemeralLife::Ready { .. } | EphemeralLife::Stopping { .. }) => {
                    ephemeral(id, life, Vec::new())
                }
            },
            BrowserModel::Persistent {
                mut id,
                baseline,
                life,
            } => match life {
                PersistentLife::Starting { token } => {
                    let effects = record_binary(&mut id, binary);
                    persistent(id, baseline, PersistentLife::Starting { token }, effects)
                }
                life @ (PersistentLife::Stopped
                | PersistentLife::Ready { .. }
                | PersistentLife::Stopping { .. }
                | PersistentLife::Copying { .. }) => persistent(id, baseline, life, Vec::new()),
            },
        }
    }

    fn on_spawn_failed(self, error: String) -> Step {
        let notice = Effect::Notice(Notice::SpawnFailed(error));
        match self {
            BrowserModel::Ephemeral { id, life } => match life {
                EphemeralLife::Starting { .. } => gone(vec![Effect::RemoveDir, notice]),
                life @ (EphemeralLife::Ready { .. } | EphemeralLife::Stopping { .. }) => {
                    ephemeral(id, life, Vec::new())
                }
            },
            BrowserModel::Persistent { id, baseline, life } => match life {
                PersistentLife::Starting { .. } => {
                    persistent(id, baseline, PersistentLife::Stopped, vec![notice])
                }
                life @ (PersistentLife::Stopped
                | PersistentLife::Ready { .. }
                | PersistentLife::Stopping { .. }
                | PersistentLife::Copying { .. }) => persistent(id, baseline, life, Vec::new()),
            },
        }
    }

    fn on_cdp_ready(self, endpoint: CdpEndpoint) -> Step {
        let effects = vec![Effect::PublishEndpoint];
        match self {
            BrowserModel::Ephemeral { mut id, life } => match life {
                EphemeralLife::Starting { token } => {
                    id.port = Some(endpoint.port);
                    ephemeral(id, EphemeralLife::Ready { token, endpoint }, effects)
                }
                life @ (EphemeralLife::Ready { .. } | EphemeralLife::Stopping { .. }) => {
                    ephemeral(id, life, Vec::new())
                }
            },
            BrowserModel::Persistent {
                mut id,
                baseline,
                life,
            } => match life {
                PersistentLife::Starting { token } => {
                    id.port = Some(endpoint.port);
                    let life = PersistentLife::Ready { token, endpoint };
                    persistent(id, baseline, life, effects)
                }
                life @ (PersistentLife::Stopped
                | PersistentLife::Ready { .. }
                | PersistentLife::Stopping { .. }
                | PersistentLife::Copying { .. }) => persistent(id, baseline, life, Vec::new()),
            },
        }
    }

    fn on_cdp_timeout(self) -> Step {
        match self {
            BrowserModel::Ephemeral { mut id, life } => match life {
                EphemeralLife::Starting { token } => {
                    id.port = None;
                    let effects = vec![Effect::Stop { token }, Effect::Notice(Notice::CdpTimeout)];
                    ephemeral(id, EphemeralLife::Stopping { token }, effects)
                }
                life @ (EphemeralLife::Ready { .. } | EphemeralLife::Stopping { .. }) => {
                    ephemeral(id, life, Vec::new())
                }
            },
            BrowserModel::Persistent {
                mut id,
                baseline,
                life,
            } => match life {
                PersistentLife::Starting { token } => {
                    id.port = None;
                    let effects = vec![Effect::Stop { token }, Effect::Notice(Notice::CdpTimeout)];
                    let then = AfterStop::Stay;
                    persistent(
                        id,
                        baseline,
                        PersistentLife::Stopping { token, then },
                        effects,
                    )
                }
                life @ (PersistentLife::Stopped
                | PersistentLife::Ready { .. }
                | PersistentLife::Stopping { .. }
                | PersistentLife::Copying { .. }) => persistent(id, baseline, life, Vec::new()),
            },
        }
    }

    fn on_died(self) -> Step {
        match self {
            BrowserModel::Ephemeral { id, life } => match life {
                EphemeralLife::Starting { .. } | EphemeralLife::Ready { .. } => {
                    gone(vec![Effect::UnpublishEndpoint, Effect::RemoveDir])
                }
                // The stop worker reports `Stopped`.
                life @ EphemeralLife::Stopping { .. } => ephemeral(id, life, Vec::new()),
            },
            BrowserModel::Persistent { id, baseline, life } => match life {
                PersistentLife::Starting { .. } | PersistentLife::Ready { .. } => persistent(
                    id,
                    baseline,
                    PersistentLife::Stopped,
                    vec![Effect::UnpublishEndpoint],
                ),
                life @ (PersistentLife::Stopped
                | PersistentLife::Stopping { .. }
                | PersistentLife::Copying { .. }) => persistent(id, baseline, life, Vec::new()),
            },
        }
    }

    fn on_stopped(self, tokens: &mut TokenSource) -> Step {
        match self {
            BrowserModel::Ephemeral { id, life } => match life {
                EphemeralLife::Stopping { .. } => gone(vec![Effect::RemoveDir]),
                life @ (EphemeralLife::Starting { .. } | EphemeralLife::Ready { .. }) => {
                    ephemeral(id, life, Vec::new())
                }
            },
            BrowserModel::Persistent { id, baseline, life } => match life {
                PersistentLife::Stopping { then, .. } => match then {
                    AfterStop::Stay => {
                        persistent(id, baseline, PersistentLife::Stopped, Vec::new())
                    }
                    AfterStop::Restart => start(id, baseline, tokens, Vec::new()),
                    AfterStop::Delete => gone(vec![Effect::RemoveDir]),
                    AfterStop::Copy { op, then } => persistent(
                        id,
                        baseline,
                        PersistentLife::Copying { op, then },
                        vec![Effect::Copy(op)],
                    ),
                },
                life @ (PersistentLife::Stopped
                | PersistentLife::Starting { .. }
                | PersistentLife::Ready { .. }
                | PersistentLife::Copying { .. }) => persistent(id, baseline, life, Vec::new()),
            },
        }
    }

    fn on_copy_done(self, result: Result<(), CopyError>, tokens: &mut TokenSource) -> Step {
        match self {
            BrowserModel::Ephemeral { id, life } => ephemeral(id, life, Vec::new()),
            BrowserModel::Persistent { id, baseline, life } => match life {
                PersistentLife::Copying { op, then } => match then {
                    AfterCopy::Restart => {
                        let (baseline, effects) = copied(op, baseline, result);
                        start(id, baseline, tokens, effects)
                    }
                    AfterCopy::Stay => {
                        let (baseline, effects) = copied(op, baseline, result);
                        persistent(id, baseline, PersistentLife::Stopped, effects)
                    }
                    AfterCopy::Delete => gone(vec![Effect::RemoveDir]),
                },
                life @ (PersistentLife::Stopped
                | PersistentLife::Starting { .. }
                | PersistentLife::Ready { .. }
                | PersistentLife::Stopping { .. }) => persistent(id, baseline, life, Vec::new()),
            },
        }
    }

    fn on_close(self) -> Step {
        match self {
            BrowserModel::Ephemeral { id, life } => stop_ephemeral(id, life),
            BrowserModel::Persistent { id, baseline, life } => {
                close_persistent(id, baseline, life, Vec::new())
            }
        }
    }

    fn on_save_baseline(self) -> Step {
        let then = AfterStop::Copy {
            op: CopyOp::SaveBaseline,
            then: AfterCopy::Restart,
        };
        match self {
            // Persistent the moment it is chosen: the meta is written first,
            // so no failure or exit from here on can sweep the profile.
            BrowserModel::Ephemeral { id, life } => match life {
                EphemeralLife::Starting { token } | EphemeralLife::Ready { token, .. } => {
                    stop_persistent(id, Baseline::None, token, then, vec![Effect::WriteMeta])
                }
                life @ EphemeralLife::Stopping { .. } => ephemeral(id, life, Vec::new()),
            },
            BrowserModel::Persistent { id, baseline, life } => match life {
                PersistentLife::Stopped => persistent(
                    id,
                    baseline,
                    PersistentLife::Copying {
                        op: CopyOp::SaveBaseline,
                        then: AfterCopy::Stay,
                    },
                    vec![Effect::Copy(CopyOp::SaveBaseline)],
                ),
                PersistentLife::Starting { token } | PersistentLife::Ready { token, .. } => {
                    stop_persistent(id, baseline, token, then, Vec::new())
                }
                life @ (PersistentLife::Stopping { .. } | PersistentLife::Copying { .. }) => {
                    persistent(id, baseline, life, Vec::new())
                }
            },
        }
    }

    fn on_reset_to_baseline(self) -> Step {
        match self {
            BrowserModel::Ephemeral { id, life } => ephemeral(id, life, Vec::new()),
            BrowserModel::Persistent { id, baseline, life } => match baseline {
                Baseline::None => persistent(id, baseline, life, Vec::new()),
                Baseline::Saved => match life {
                    PersistentLife::Stopped => persistent(
                        id,
                        baseline,
                        PersistentLife::Copying {
                            op: CopyOp::ResetToBaseline,
                            then: AfterCopy::Stay,
                        },
                        vec![Effect::Copy(CopyOp::ResetToBaseline)],
                    ),
                    PersistentLife::Starting { token } | PersistentLife::Ready { token, .. } => {
                        let then = AfterStop::Copy {
                            op: CopyOp::ResetToBaseline,
                            then: AfterCopy::Restart,
                        };
                        stop_persistent(id, baseline, token, then, Vec::new())
                    }
                    life @ (PersistentLife::Stopping { .. } | PersistentLife::Copying { .. }) => {
                        persistent(id, baseline, life, Vec::new())
                    }
                },
            },
        }
    }

    fn on_delete(self) -> Step {
        match self {
            BrowserModel::Ephemeral { id, life } => stop_ephemeral(id, life),
            BrowserModel::Persistent { id, baseline, life } => match life {
                PersistentLife::Stopped => gone(vec![Effect::RemoveDir]),
                PersistentLife::Starting { token } | PersistentLife::Ready { token, .. } => {
                    stop_persistent(id, baseline, token, AfterStop::Delete, Vec::new())
                }
                PersistentLife::Stopping { token, .. } => {
                    let then = AfterStop::Delete;
                    persistent(
                        id,
                        baseline,
                        PersistentLife::Stopping { token, then },
                        Vec::new(),
                    )
                }
                PersistentLife::Copying { op, .. } => {
                    let then = AfterCopy::Delete;
                    persistent(
                        id,
                        baseline,
                        PersistentLife::Copying { op, then },
                        Vec::new(),
                    )
                }
            },
        }
    }

    /// A remaining group uses the browser: it only loses its origin. A
    /// stopping ephemeral browser ends anyway.
    fn on_origin_kept(self) -> Step {
        match &self {
            BrowserModel::Ephemeral { life, .. } => match life {
                EphemeralLife::Stopping { .. } => unchanged(self),
                EphemeralLife::Starting { .. } | EphemeralLife::Ready { .. } => {
                    self.with_identity(|id| id.origin_group = None)
                }
            },
            BrowserModel::Persistent { .. } => self.with_identity(|id| id.origin_group = None),
        }
    }

    /// Every browser that is not doomed takes a new name; the same name, or
    /// a doomed browser, changes nothing.
    fn on_rename(self, name: String) -> Step {
        match self.doomed() {
            true => unchanged(self),
            false => match self.id().name == name {
                true => unchanged(self),
                false => self.with_identity(|id| id.name = name),
            },
        }
    }

    /// The same state with `change` made to its identity: [WriteMeta].
    fn with_identity(mut self, change: impl FnOnce(&mut Identity)) -> Step {
        match &mut self {
            BrowserModel::Ephemeral { id, .. } | BrowserModel::Persistent { id, .. } => change(id),
        }
        (Some(self), vec![Effect::WriteMeta])
    }

    fn on_origin_removed(self) -> Step {
        match self {
            BrowserModel::Ephemeral { id, life } => stop_ephemeral(id, life),
            BrowserModel::Persistent {
                mut id,
                baseline,
                life,
            } => {
                id.origin_group = None;
                close_persistent(id, baseline, life, vec![Effect::WriteMeta])
            }
        }
    }
}

/// `Close`, `Delete` and `OriginRemoved` on an ephemeral browser: a running
/// one is stopped for good, a stopping one goes on.
fn stop_ephemeral(id: Identity, life: EphemeralLife) -> Step {
    match life {
        EphemeralLife::Starting { token } | EphemeralLife::Ready { token, .. } => ephemeral(
            id,
            EphemeralLife::Stopping { token },
            vec![Effect::UnpublishEndpoint, Effect::Stop { token }],
        ),
        life @ EphemeralLife::Stopping { .. } => ephemeral(id, life, Vec::new()),
    }
}

/// `Stopping(token, then)` after `effects`, then [UnpublishEndpoint, Stop].
fn stop_persistent(
    id: Identity,
    baseline: Baseline,
    token: Token,
    then: AfterStop,
    mut effects: Vec<Effect>,
) -> Step {
    effects.extend([Effect::UnpublishEndpoint, Effect::Stop { token }]);
    persistent(
        id,
        baseline,
        PersistentLife::Stopping { token, then },
        effects,
    )
}

/// `Close` on a persistent browser, after `effects`: a running one stops and
/// stays stopped; a restart planned after a stop or copy is dropped.
fn close_persistent(
    id: Identity,
    baseline: Baseline,
    life: PersistentLife,
    effects: Vec<Effect>,
) -> Step {
    match life {
        PersistentLife::Starting { token } | PersistentLife::Ready { token, .. } => {
            stop_persistent(id, baseline, token, AfterStop::Stay, effects)
        }
        PersistentLife::Stopping { token, then } => {
            let then = match then {
                AfterStop::Restart => AfterStop::Stay,
                AfterStop::Copy { op, then } => AfterStop::Copy {
                    op,
                    then: stay_if_restart(then),
                },
                then @ (AfterStop::Stay | AfterStop::Delete) => then,
            };
            persistent(
                id,
                baseline,
                PersistentLife::Stopping { token, then },
                effects,
            )
        }
        PersistentLife::Copying { op, then } => {
            let then = stay_if_restart(then);
            persistent(id, baseline, PersistentLife::Copying { op, then }, effects)
        }
        PersistentLife::Stopped => persistent(id, baseline, PersistentLife::Stopped, effects),
    }
}

/// The baseline after a finished copy, and the effects before any restart:
/// a save records `Saved`, a failure tells the user and changes nothing.
fn copied(
    op: CopyOp,
    baseline: Baseline,
    result: Result<(), CopyError>,
) -> (Baseline, Vec<Effect>) {
    match result {
        Ok(()) => match op {
            CopyOp::SaveBaseline => (Baseline::Saved, vec![Effect::WriteMeta]),
            CopyOp::ResetToBaseline => (baseline, Vec::new()),
        },
        Err(CopyError(error)) => (
            baseline,
            vec![Effect::Notice(Notice::CopyFailed { op, error })],
        ),
    }
}

fn stay_if_restart(then: AfterCopy) -> AfterCopy {
    match then {
        AfterCopy::Restart => AfterCopy::Stay,
        then @ (AfterCopy::Stay | AfterCopy::Delete) => then,
    }
}

/// What [`BrowserModel::step`] returns: the model (`None`: gone) and the
/// effects to run, in order.
pub type Step = (Option<BrowserModel>, Vec<Effect>);

impl Event {
    /// The incarnation a token event is about.
    pub fn token(&self) -> Option<Token> {
        match self {
            Event::Spawned { token, .. }
            | Event::SpawnFailed { token, .. }
            | Event::CdpReady { token, .. }
            | Event::CdpTimeout { token }
            | Event::Died { token }
            | Event::Stopped { token } => Some(*token),
            Event::Start
            | Event::CopyDone { .. }
            | Event::Close
            | Event::SaveBaseline
            | Event::ResetToBaseline
            | Event::Delete
            | Event::OriginRemoved { .. }
            | Event::Rename { .. } => None,
        }
    }
}

fn unchanged(model: BrowserModel) -> Step {
    (Some(model), Vec::new())
}

fn ephemeral(id: Identity, life: EphemeralLife, effects: Vec<Effect>) -> Step {
    (Some(BrowserModel::Ephemeral { id, life }), effects)
}

fn persistent(
    id: Identity,
    baseline: Baseline,
    life: PersistentLife,
    effects: Vec<Effect>,
) -> Step {
    (
        Some(BrowserModel::Persistent { id, baseline, life }),
        effects,
    )
}

fn gone(effects: Vec<Effect>) -> Step {
    (None, effects)
}

/// Every `Spawn` carries the new token, the session's port and the pinned
/// binary.
fn spawn_effect(token: Token, id: &Identity) -> Effect {
    Effect::Spawn {
        token,
        port: id.port,
        binary: id.binary.clone(),
    }
}

/// `Starting(new)` after `effects`, then [`Effect::Spawn`].
fn start(
    id: Identity,
    baseline: Baseline,
    tokens: &mut TokenSource,
    mut effects: Vec<Effect>,
) -> Step {
    let token = tokens.next();
    effects.push(spawn_effect(token, &id));
    persistent(id, baseline, PersistentLife::Starting { token }, effects)
}

/// `Spawned` in `Starting`: pin `binary`; tell the user when it replaces
/// another one.
fn record_binary(id: &mut Identity, binary: String) -> Vec<Effect> {
    let effects = match id.binary.take() {
        None => vec![Effect::WriteMeta],
        Some(from) => match from == binary {
            true => Vec::new(),
            false => {
                let to = binary.clone();
                vec![
                    Effect::WriteMeta,
                    Effect::Notice(Notice::BinaryChanged { from, to }),
                ]
            }
        },
    };
    id.binary = Some(binary);
    effects
}

fn restart_if_stay(then: AfterCopy) -> AfterCopy {
    match then {
        AfterCopy::Stay => AfterCopy::Restart,
        then @ (AfterCopy::Restart | AfterCopy::Delete) => then,
    }
}

/// What the app does with a browser on exit, which does not go through
/// [`BrowserModel::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitAction {
    Keep,
    /// Remove the browser directory within the exit budget.
    Remove,
}

/// The "Save baseline" entry of the browser menus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveEntry {
    /// "Save baseline", without confirmation.
    Save,
    /// "Update baseline…": replaces the saved one, with confirmation.
    Update,
    Unavailable,
}

/// What the tab and `+` menus of a browser offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Menu {
    pub save: SaveEntry,
    pub reset: bool,
    pub delete: bool,
    pub close: bool,
    /// The lock icon on the tab: the browser is persistent.
    pub lock: bool,
    /// "Rename…": every browser that is not doomed.
    pub rename: bool,
}

/// Where a browser is on its way, as the `+` menu and the CLI snapshot see
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunState {
    Ready(CdpEndpoint),
    /// Runs or will run by itself, without an endpoint yet.
    Coming,
    /// Stopped, or stopping and staying stopped.
    Stopped,
    /// Doomed: it can only end.
    Going,
}

/// A browser menu action that may need a confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserAction {
    SaveBaseline,
    ResetToBaseline,
    Delete,
}

/// The texts of a confirmation dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirm {
    pub heading: String,
    pub body: String,
    pub confirm_label: String,
    pub destructive: bool,
}

impl BrowserModel {
    /// The CDP endpoint, only while `Ready`.
    pub fn endpoint(&self) -> Option<&CdpEndpoint> {
        match self {
            BrowserModel::Ephemeral { life, .. } => match life {
                EphemeralLife::Ready { endpoint, .. } => Some(endpoint),
                EphemeralLife::Starting { .. } | EphemeralLife::Stopping { .. } => None,
            },
            BrowserModel::Persistent { life, .. } => match life {
                PersistentLife::Ready { endpoint, .. } => Some(endpoint),
                PersistentLife::Stopped
                | PersistentLife::Starting { .. }
                | PersistentLife::Stopping { .. }
                | PersistentLife::Copying { .. } => None,
            },
        }
    }

    /// Whether the browser runs or will run again by itself; what
    /// `browser_open` of its group saves.
    pub fn wants_running(&self) -> bool {
        match self {
            BrowserModel::Ephemeral { life, .. } => match life {
                EphemeralLife::Starting { .. } | EphemeralLife::Ready { .. } => true,
                EphemeralLife::Stopping { .. } => false,
            },
            BrowserModel::Persistent { life, .. } => match life {
                PersistentLife::Starting { .. } | PersistentLife::Ready { .. } => true,
                PersistentLife::Stopped => false,
                PersistentLife::Stopping { then, .. } => match then {
                    AfterStop::Restart => true,
                    AfterStop::Stay | AfterStop::Delete => false,
                    AfterStop::Copy { then, .. } => restarts(then),
                },
                PersistentLife::Copying { then, .. } => restarts(then),
            },
        }
    }

    /// Whether the browser can only end: no event leads out of here.
    pub fn doomed(&self) -> bool {
        match self {
            BrowserModel::Ephemeral { life, .. } => match life {
                EphemeralLife::Stopping { .. } => true,
                EphemeralLife::Starting { .. } | EphemeralLife::Ready { .. } => false,
            },
            BrowserModel::Persistent { life, .. } => match life {
                PersistentLife::Stopped
                | PersistentLife::Starting { .. }
                | PersistentLife::Ready { .. } => false,
                PersistentLife::Stopping { then, .. } => match then {
                    AfterStop::Delete => true,
                    AfterStop::Stay | AfterStop::Restart => false,
                    AfterStop::Copy { then, .. } => deletes(then),
                },
                PersistentLife::Copying { then, .. } => deletes(then),
            },
        }
    }

    /// Every ephemeral and every doomed persistent browser is removed on exit.
    pub fn quit(&self) -> QuitAction {
        match self {
            BrowserModel::Ephemeral { .. } => QuitAction::Remove,
            BrowserModel::Persistent { .. } => match self.doomed() {
                true => QuitAction::Remove,
                false => QuitAction::Keep,
            },
        }
    }

    /// `Ready` while ready, `Coming` while it wants to run without an
    /// endpoint, `Going` while doomed, `Stopped` otherwise.
    pub fn run_state(&self) -> RunState {
        match self.doomed() {
            true => RunState::Going,
            false => match self.endpoint() {
                Some(endpoint) => RunState::Ready(endpoint.clone()),
                None => match self.wants_running() {
                    true => RunState::Coming,
                    false => RunState::Stopped,
                },
            },
        }
    }

    pub fn menu(&self) -> Menu {
        let busy = |lock| Menu {
            save: SaveEntry::Unavailable,
            reset: false,
            delete: !self.doomed(),
            close: self.wants_running(),
            lock,
            rename: !self.doomed(),
        };
        match self {
            BrowserModel::Ephemeral { life, .. } => match life {
                EphemeralLife::Starting { .. } | EphemeralLife::Ready { .. } => Menu {
                    save: SaveEntry::Save,
                    reset: false,
                    delete: true,
                    close: true,
                    lock: false,
                    rename: true,
                },
                EphemeralLife::Stopping { .. } => busy(false),
            },
            BrowserModel::Persistent { baseline, life, .. } => {
                let (save, reset) = match baseline {
                    Baseline::None => (SaveEntry::Save, false),
                    Baseline::Saved => (SaveEntry::Update, true),
                };
                let idle = |close| Menu {
                    save,
                    reset,
                    delete: true,
                    close,
                    lock: true,
                    rename: true,
                };
                match life {
                    PersistentLife::Stopped => idle(false),
                    PersistentLife::Starting { .. } | PersistentLife::Ready { .. } => idle(true),
                    PersistentLife::Stopping { .. } | PersistentLife::Copying { .. } => busy(true),
                }
            }
        }
    }
}

fn restarts(then: &AfterCopy) -> bool {
    match then {
        AfterCopy::Restart => true,
        AfterCopy::Stay | AfterCopy::Delete => false,
    }
}

fn deletes(then: &AfterCopy) -> bool {
    match then {
        AfterCopy::Delete => true,
        AfterCopy::Restart | AfterCopy::Stay => false,
    }
}

/// The confirmation `action` needs, given what the menu offered; `None`: go
/// on without asking. Only the first "Save baseline" goes on at once (and an
/// unavailable one, which the model ignores).
pub fn confirm(action: UserAction, menu: &Menu) -> Option<Confirm> {
    let ask = |heading: &str, body: &str, confirm_label: &str| {
        Some(Confirm {
            heading: heading.into(),
            body: body.into(),
            confirm_label: confirm_label.into(),
            destructive: true,
        })
    };
    match action {
        UserAction::SaveBaseline => match menu.save {
            SaveEntry::Save | SaveEntry::Unavailable => None,
            SaveEntry::Update => ask(
                "Update baseline?",
                "The saved baseline is replaced by the browser's current state. \
                 The old baseline cannot be restored.",
                "Update",
            ),
        },
        UserAction::ResetToBaseline => ask(
            "Reset to baseline?",
            "The browser's profile is replaced by its saved baseline: history, \
             open pages and logins since then are lost.",
            "Reset",
        ),
        UserAction::Delete => {
            let body = match menu.lock {
                true => {
                    "The browser's profile, its baseline and its settings are deleted. \
                     This cannot be undone."
                }
                false => "The browser is closed and its profile deleted.",
            };
            ask("Delete browser completely?", body, "Delete")
        }
    }
}

// lifecycle:end

/// Whether a step from a model with meta `before` to one with meta `after`
/// must have `after` on disk before the new model is installed and any of
/// the step's effects runs: an ephemeral browser that turns persistent (Save
/// baseline). Until that meta is written, the next start's sweep would
/// remove the profile the user chose to keep. Pure.
pub fn meta_first(before: &BrowserMeta, after: &BrowserMeta) -> bool {
    let was_ephemeral = match before.persistence {
        Some(PersistenceMeta::Ephemeral) => true,
        Some(PersistenceMeta::Persistent { .. } | PersistenceMeta::Unknown) | None => false,
    };
    let is_persistent = match after.persistence {
        Some(PersistenceMeta::Persistent { .. }) | None => true,
        Some(PersistenceMeta::Ephemeral | PersistenceMeta::Unknown) => false,
    };
    was_ephemeral && is_persistent
}

/// How a step's (or [`BrowserModel::create`]'s) result is committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Commit {
    /// Install `model`, run `effects`, then feed `then` first, if any.
    Go {
        model: BrowserModel,
        effects: Vec<Effect>,
        then: Option<Event>,
    },
    /// The meta of a browser turning persistent could not be written: put
    /// `model` (the one before the step) back, run nothing, and tell the
    /// user `error`.
    Refused { model: BrowserModel, error: String },
}

/// Runs one browser's events to the end, as the app's executor does:
/// `effects` first, then the events of `queue` in order, each `step`ped and
/// its effects `run` before the next event; a synchronous effect pushes its
/// result event onto `queue`. One queue and a loop, never recursion, so a
/// long chain of events costs no stack. `step` returns `None` when the
/// browser has no model any more, which ends the run. `ctx` is the caller
/// (the app), handed to both. Pure: the closures are the only effects.
pub fn drain<C>(
    ctx: &mut C,
    queue: std::collections::VecDeque<Event>,
    effects: Vec<Effect>,
    run: &mut impl FnMut(&mut C, Effect, &mut std::collections::VecDeque<Event>),
    step: &mut impl FnMut(&mut C, Event, &mut std::collections::VecDeque<Event>) -> Option<Vec<Effect>>,
) {
    let mut queue = queue;
    let mut effects = effects;
    loop {
        for effect in std::mem::take(&mut effects) {
            run(ctx, effect, &mut queue);
        }
        let Some(event) = queue.pop_front() else {
            return;
        };
        let Some(next) = step(ctx, event, &mut queue) else {
            return;
        };
        effects = next;
    }
}

/// Commit `next` and its `effects`, coming from `before` (`None`: a browser
/// [`BrowserModel::create`] just made). Where the meta must be on disk
/// first — a new browser, or [`meta_first`] — `write` writes `next`'s meta
/// before anything is installed or run. Pure: `write` is the only I/O, and
/// a test fabricates it.
pub fn commit(
    before: Option<BrowserModel>,
    next: BrowserModel,
    effects: Vec<Effect>,
    write: impl FnOnce(&BrowserMeta) -> Result<(), String>,
) -> Commit {
    let first = before
        .as_ref()
        .is_none_or(|before| meta_first(&before.meta(), &next.meta()));
    if !first {
        return Commit::Go {
            model: next,
            effects,
            then: None,
        };
    }
    match (write(&next.meta()), before) {
        (Ok(()), _) => Commit::Go {
            model: next,
            effects,
            then: None,
        },
        (Err(error), Some(before)) => Commit::Refused {
            model: before,
            error,
        },
        // A new browser: its start fails as a failed spawn does (no spawn,
        // its directory removed, the user told), so a crash can never leave
        // a profile without a meta behind.
        (Err(error), None) => {
            let then = next.token().map(|token| Event::SpawnFailed {
                token,
                error: format!("The browser's settings could not be written: {error}"),
            });
            Commit::Go {
                model: next,
                effects: Vec::new(),
                then,
            }
        }
    }
}

impl Menu {
    /// The menu as offered while start-up maintenance is or is not done:
    /// until then Save, Reset and Delete are unavailable (an orphan of the
    /// profile may still be ending, and the sweep may still remove a copy's
    /// `.tmp`); Close and the lock are as they are. Pure.
    pub fn gated(self, maintenance_done: bool) -> Menu {
        match maintenance_done {
            true => self,
            false => Menu {
                save: SaveEntry::Unavailable,
                reset: false,
                delete: false,
                ..self
            },
        }
    }
}

/// Whether menu action `action` may reach the model now: every one of them
/// waits for start-up maintenance (see [`Menu::gated`]). Pure.
pub fn action_allowed(action: UserAction, maintenance_done: bool) -> bool {
    match action {
        UserAction::SaveBaseline | UserAction::ResetToBaseline | UserAction::Delete => {
            maintenance_done
        }
    }
}

/// `groups` as [`plan_migration`] should see them: a link to a browser of
/// the pre-migration `scan` that yields no model (`yields_model`: its
/// directory missing or trash, its meta unreadable, `Unknown`, `Ephemeral`
/// or naming another uuid) is absent, so the migration may link the group to
/// its old profile. A link to a healthy browser, persistent or phase-2 (also
/// a replay target without `profile/`), is kept, also when several groups
/// link it (a shared home). Pure.
pub fn effective_links(groups: &[GroupRef], scan: &Scan) -> Vec<GroupRef> {
    groups
        .iter()
        .zip(kept_links(groups, scan))
        .map(|(group, browser)| GroupRef {
            browser,
            ..group.clone()
        })
        .collect()
}

/// The meta to write again for a browser whose last `WriteMeta` failed:
/// `None` for one that is gone or doomed — it needs none, and writing would
/// make its directory again. Pure.
pub fn meta_to_retry(model: Option<&BrowserModel>) -> Option<BrowserMeta> {
    model
        .filter(|model| !model.doomed())
        .map(BrowserModel::meta)
}

/// The event a menu action feeds the browser's model.
pub fn action_event(action: UserAction) -> Event {
    match action {
        UserAction::SaveBaseline => Event::SaveBaseline,
        UserAction::ResetToBaseline => Event::ResetToBaseline,
        UserAction::Delete => Event::Delete,
    }
}

/// One entry of the browser menus (tab context menu, a stopped browser's
/// `+` submenu). "Save baseline" and "Update baseline…" are two entries, at
/// most one of them enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuEntry {
    Rename,
    SaveBaseline,
    UpdateBaseline,
    Reset,
    Delete,
    Close,
}

impl MenuEntry {
    /// Every entry, in menu order.
    pub const ALL: [MenuEntry; 6] = [
        MenuEntry::Rename,
        MenuEntry::SaveBaseline,
        MenuEntry::UpdateBaseline,
        MenuEntry::Reset,
        MenuEntry::Delete,
        MenuEntry::Close,
    ];

    /// Whether `menu` offers this entry now.
    pub fn enabled(self, menu: &Menu) -> bool {
        match self {
            MenuEntry::SaveBaseline => menu.save == SaveEntry::Save,
            MenuEntry::UpdateBaseline => menu.save == SaveEntry::Update,
            MenuEntry::Reset => menu.reset,
            MenuEntry::Delete => menu.delete,
            MenuEntry::Close => menu.close,
            MenuEntry::Rename => menu.rename,
        }
    }

    /// The user action behind the entry; `None` for "Close browser", which
    /// has its own message, and for "Rename…", which opens a dialog.
    pub fn action(self) -> Option<UserAction> {
        match self {
            MenuEntry::SaveBaseline | MenuEntry::UpdateBaseline => Some(UserAction::SaveBaseline),
            MenuEntry::Reset => Some(UserAction::ResetToBaseline),
            MenuEntry::Delete => Some(UserAction::Delete),
            MenuEntry::Close | MenuEntry::Rename => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            MenuEntry::SaveBaseline => "Save baseline",
            MenuEntry::UpdateBaseline => "Update baseline…",
            MenuEntry::Reset => "Reset to baseline…",
            MenuEntry::Delete => "Delete completely…",
            MenuEntry::Close => "Close browser",
            MenuEntry::Rename => "Rename…",
        }
    }

    /// The entry's action name, unique among the entries.
    pub fn name(self) -> &'static str {
        match self {
            MenuEntry::SaveBaseline => "save-baseline",
            MenuEntry::UpdateBaseline => "update-baseline",
            MenuEntry::Reset => "reset-to-baseline",
            MenuEntry::Delete => "delete",
            MenuEntry::Close => "close",
            MenuEntry::Rename => "rename",
        }
    }
}

/// How a [`Notice`] reaches the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeChannel {
    /// A dialog, at most one per start-up batch of browser restores.
    StartDialog,
    Dialog,
    Toast,
}

/// How to tell the user `notice`, and the text.
pub fn notice_show(notice: &Notice) -> (NoticeChannel, String) {
    match notice {
        Notice::SpawnFailed(error) => (NoticeChannel::StartDialog, error.clone()),
        Notice::CdpTimeout => (
            NoticeChannel::Toast,
            "The browser published no CDP endpoint within 10 seconds and was stopped.".into(),
        ),
        Notice::CopyFailed { op, error } => {
            let what = match op {
                CopyOp::SaveBaseline => "The browser's baseline could not be saved",
                CopyOp::ResetToBaseline => "The browser could not be reset to its baseline",
            };
            (NoticeChannel::Dialog, format!("{what}: {error}"))
        }
        Notice::BinaryChanged { from, to } => (
            NoticeChannel::Dialog,
            format!(
                "The browser's profile was made with {from}, which was not found, so it \
                 was started with {to}. Logins saved with {from} will be missing."
            ),
        ),
    }
}

/// The browsers found at start-up: see [`startup_models`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StartupModels {
    /// Every browser that yields a model, stopped, with whether its meta is
    /// to be written once (a phase-2 meta).
    pub models: Vec<(BrowserModel, bool)>,
    /// One line per browser directory that is left alone and reported: an
    /// unreadable meta, a meta of a later version (`Unknown`), one that
    /// names another uuid than its directory, or no meta in a directory
    /// that holds more than a `write_meta` temp file.
    pub problems: Vec<String>,
}

/// Load every browser of the start-up `scan` ([`BrowserModel::load`]). Trash,
/// directories without a meta and ephemeral browsers (the sweep's) are
/// skipped silently.
pub fn startup_models(scan: &Scan) -> StartupModels {
    let mut found = StartupModels::default();
    for entry in scan.browsers.iter().filter(|e| !is_trash(&e.name)) {
        let name = &entry.name;
        match &entry.meta {
            // An empty directory, or one with only a `write_meta` temp file,
            // is the sweep's; anything else without a meta is reported.
            MetaRead::Missing if entry.children.is_empty() || entry.children == [META_TMP] => {}
            MetaRead::Missing => found.problems.push(format!("{name}: no meta.json")),
            MetaRead::Unreadable(err) => {
                found
                    .problems
                    .push(format!("{name}: unreadable meta.json ({err})"));
            }
            MetaRead::Ok(meta) if &meta.uuid != name => {
                found.problems.push(format!(
                    "{name}: meta.json names another browser ({})",
                    meta.uuid
                ));
            }
            MetaRead::Ok(meta) => match BrowserModel::load(meta.clone()) {
                Load::Model { model, rewrite } => found.models.push((model, rewrite)),
                Load::Skip => match meta.persistence {
                    Some(PersistenceMeta::Unknown) => found
                        .problems
                        .push(format!("{name}: written by a newer version of kabelsalat")),
                    Some(PersistenceMeta::Ephemeral | PersistenceMeta::Persistent { .. })
                    | None => {}
                },
            },
        }
    }
    found
}

/// Regenerable Chromium caches, skipped by [`copy_profile`] at any depth.
const CACHE_DIRS: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "GrShaderCache",
    "GraphiteDawnCache",
    "ShaderCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "component_crx_cache",
    "extensions_crx_cache",
];

/// Per-run files of a running Chromium, never copied.
const RUNTIME_FILES: &[&str] = &[
    "SingletonLock",
    "SingletonCookie",
    "SingletonSocket",
    "DevToolsActivePort",
];

const BASELINE_DIR: &str = "baseline";
const TMP_SUFFIX: &str = ".tmp";
const OLD_SUFFIX: &str = ".old";

/// Copy the profile tree `from` to the new directory `to` (its parent must
/// exist). Symlinks are recreated as symlinks, never followed; the runtime
/// files and `CACHE_DIRS` are skipped; file modes are kept and every
/// directory is created 0700. Other file types (sockets, fifos) are skipped.
/// On error `to` may hold a partial copy; the caller removes it.
pub fn copy_profile(from: &Path, to: &Path) -> io::Result<()> {
    let entries = fs::read_dir(from)?;
    create_one_private_dir(to)?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if RUNTIME_FILES.iter().any(|skip| name == *skip) {
            continue;
        }
        let kind = entry.file_type()?;
        let target = to.join(&name);
        if kind.is_symlink() {
            copy_symlink(&entry.path(), &target)?;
        } else if kind.is_dir() {
            if !CACHE_DIRS.iter().any(|cache| name == *cache) {
                copy_profile(&entry.path(), &target)?;
            }
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(link: &Path, target: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(link)?, target)
}

#[cfg(not(unix))]
fn copy_symlink(_link: &Path, _target: &Path) -> io::Result<()> {
    Ok(())
}

/// `mkdir` with mode 0700; the parent must exist.
fn create_one_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// `sync_all` every file and directory of the tree at `path`, not following
/// symlinks, so a copy is on disk before the version it replaces goes.
fn sync_tree(path: &Path) -> io::Result<()> {
    let kind = fs::symlink_metadata(path)?.file_type();
    if kind.is_dir() {
        for entry in fs::read_dir(path)? {
            sync_tree(&entry?.path())?;
        }
        sync_dir(path)
    } else if kind.is_file() {
        fs::File::open(path)?.sync_all()
    } else {
        Ok(())
    }
}

/// `sync_all` the directory `dir` itself (its entries, as renames left
/// them); a no-op where directories cannot be opened as files.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return fs::File::open(dir)?.sync_all();
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Why a [`swap_copy`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyError(pub String);

/// `(source, target)` directory names of a copy.
fn copy_dirs(op: CopyOp) -> (&'static str, &'static str) {
    match op {
        CopyOp::SaveBaseline => (PROFILE_DIR, BASELINE_DIR),
        CopyOp::ResetToBaseline => (BASELINE_DIR, PROFILE_DIR),
    }
}

// sdlint: implements BrowserDirectory
/// Save baseline / reset inside `browser_dir`, with Chromium stopped:
/// [`copy_profile`] the source to `<target>.tmp` and sync it to disk, rename
/// the old target to `<target>.old`, the `.tmp` to the target, sync the
/// browser directory, and delete the `.old`.
///
/// A `<target>.old` without `<target>` is the previous version a failed
/// rename could not put back: it is renamed back first (the old version
/// wins, as in the sweep), and if that fails nothing else happens. A
/// leftover `.tmp`, or a `.old` next to its target, is stale and replaced.
/// On a failed copy the `.tmp` is removed and the target is untouched. If
/// the `.tmp` cannot be renamed to the target, the `.old` is renamed back;
/// should that fail too, the error says so and nothing is removed: the
/// target is missing and the `.old` holds the previous version. A lone
/// `profile.old` is renamed back by the browser's next start
/// ([`start_step`]); a lone `baseline.old` by the next app start's sweep,
/// if the browser's meta is known then, or else by the next Save or Reset
/// (the first step above). Runs on the caller's thread.
pub fn swap_copy(browser_dir: &Path, op: CopyOp) -> Result<(), CopyError> {
    swap_copy_by(browser_dir, op, |from, to| fs::rename(from, to))
}

/// [`swap_copy`] with its renames injected, so a test can make one fail.
fn swap_copy_by(
    browser_dir: &Path,
    op: CopyOp,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> Result<(), CopyError> {
    let (source, target) = copy_dirs(op);
    let source = browser_dir.join(source);
    let tmp = browser_dir.join(format!("{target}{TMP_SUFFIX}"));
    let old = browser_dir.join(format!("{target}{OLD_SUFFIX}"));
    let target = browser_dir.join(target);
    let present = |path: &Path| fs::symlink_metadata(path).is_ok();
    if present(&old)
        && !present(&target)
        && let Err(err) = rename(&old, &target)
    {
        return Err(CopyError(format!(
            "{} could not be renamed back to {}: {err}",
            old.display(),
            target.display()
        )));
    }
    let mut restore_failed = None;
    let swapped = remove_if_present(&tmp)
        .and_then(|()| copy_profile(&source, &tmp))
        .and_then(|()| sync_tree(&tmp))
        .and_then(|()| {
            let had_target = present(&target);
            if had_target {
                remove_if_present(&old)?;
                rename(&target, &old)?;
            }
            if let Err(err) = rename(&tmp, &target) {
                if had_target && let Err(restore) = rename(&old, &target) {
                    restore_failed = Some(restore);
                }
                return Err(err);
            }
            Ok(had_target)
        });
    match swapped {
        Ok(had_target) => {
            // The new target is in place (and, once the directory is
            // synced, on disk); a `.old` left by a failed sync or delete is
            // removed by the next sweep or the next copy.
            if had_target && sync_dir(browser_dir).is_ok() {
                let _ = remove_if_present(&old);
            }
            Ok(())
        }
        Err(err) => match restore_failed {
            None => {
                let _ = remove_if_present(&tmp);
                Err(CopyError(format!(
                    "copying {} to {}: {err}",
                    source.display(),
                    target.display()
                )))
            }
            Some(restore) => Err(CopyError(format!(
                "copying {} to {}: {err}; putting the previous version back \
                 failed too ({restore}): {} is missing and {} holds the previous \
                 version, nothing was removed",
                source.display(),
                target.display(),
                target.display(),
                old.display()
            ))),
        },
    }
}

/// Remove `path` (a tree, or a file or symlink itself); absent is fine.
fn remove_if_present(path: &Path) -> io::Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(err) => Err(err),
    };
    match removed {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

// --- phase 4: naming, home choice, the `+` menu ------------------------------

/// Browser names that cannot be chosen: `list` is the subcommand
/// `kabelsalat browser list`.
pub const RESERVED_NAMES: [&str; 1] = ["list"];

/// Why [`check_name`] rejects a browser name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    /// Empty after trimming.
    Empty,
    /// Holds a control character (tab, newline, …).
    ControlChar,
    /// Starts with `-`, so it would parse as a flag.
    LeadingDash,
    /// One of [`RESERVED_NAMES`].
    Reserved,
    /// Another browser has this name (exact, case-sensitive).
    Taken,
}

/// The trimmed `name` if it is a valid browser name not in `taken` (exact,
/// case-sensitive). `taken` is every model's name except the browser being
/// renamed. Pure.
pub fn check_name(name: &str, taken: &[&str]) -> Result<String, NameError> {
    let name = name.trim();
    if name.is_empty() {
        Err(NameError::Empty)
    } else if name.chars().any(char::is_control) {
        Err(NameError::ControlChar)
    } else if name.starts_with('-') {
        Err(NameError::LeadingDash)
    } else if RESERVED_NAMES.contains(&name) {
        Err(NameError::Reserved)
    } else if taken.contains(&name) {
        Err(NameError::Taken)
    } else {
        Ok(name.to_string())
    }
}

/// A group name as a name base: control characters become spaces, trimmed,
/// leading '-' stripped (then trimmed again), "browser" if empty or
/// reserved. Pure.
pub fn name_base(group_name: &str) -> String {
    given_name_base(group_name).unwrap_or_else(|| "browser".to_string())
}

/// [`name_base`] without the fallback: `None` where it would fall back to
/// "browser" because the group has no usable name. Pure.
fn given_name_base(group_name: &str) -> Option<String> {
    let spaced: String = group_name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let base = spaced.trim().trim_start_matches('-').trim();
    if base.is_empty() || RESERVED_NAMES.contains(&base) {
        None
    } else {
        Some(base.to_string())
    }
}

/// `base` if free, else `base 2`, `base 3`, … — the first free one. Pure.
pub fn auto_name(base: &str, taken: &[&str]) -> String {
    std::iter::once(base.to_string())
        .chain((2u64..).map(|n| format!("{base} {n}")))
        .find(|name| !taken.contains(&name.as_str()))
        .unwrap_or_else(|| base.to_string())
}

/// How a browser is shown: its name, or `browser <uuid[..8]>` for a legacy
/// browser with an empty (or blank) name. Pure.
pub fn display_name(name: &str, uuid: &str) -> String {
    if name.trim().is_empty() {
        format!("browser {}", uuid.chars().take(8).collect::<String>())
    } else {
        name.to_string()
    }
}

/// A browser tab's title: [`display_name`], with ` · home` for the active
/// group's home. Pure.
pub fn tab_title(name: &str, uuid: &str, home: bool) -> String {
    let name = display_name(name, uuid);
    if home {
        format!("{name} · home")
    } else {
        name
    }
}

/// A browser as [`home_choice`] sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeCandidate {
    pub uuid: String,
    pub name: String,
    pub persistent: bool,
    pub doomed: bool,
}

/// The home a group without one gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeChoice {
    /// Make this existing browser (by uuid) the home.
    Adopt(String),
    /// Create a new browser with this name.
    Create(String),
}

// sdlint: implements HomeLinks
/// The home of group `group_name`: the first persistent, non-doomed browser
/// of `browsers` named exactly [`name_base`]`(group_name)`, running or not;
/// else a new browser named [`auto_name`] of that base among all names. An
/// ephemeral browser is never adopted, and a group without a usable name
/// (empty, blank, dashes only or reserved, where [`name_base`] falls back
/// to "browser") never adopts: it always gets a new browser, so an unnamed
/// group cannot take over another's saved logins. `reserved` are names no
/// browser has yet but one is waiting for (a queued "New browser…"): a new
/// home does not take them. The app passes `browsers` sorted by uuid, so
/// the choice is deterministic. Pure.
pub fn home_choice(group_name: &str, browsers: &[HomeCandidate], reserved: &[&str]) -> HomeChoice {
    let given = given_name_base(group_name);
    let base = name_base(group_name);
    match browsers
        .iter()
        .find(|b| b.persistent && !b.doomed && given.as_deref() == Some(b.name.as_str()))
    {
        Some(browser) => HomeChoice::Adopt(browser.uuid.clone()),
        None => {
            let taken: Vec<&str> = browsers
                .iter()
                .map(|b| b.name.as_str())
                .chain(reserved.iter().copied())
                .collect();
            HomeChoice::Create(auto_name(&base, &taken))
        }
    }
}

/// The home a group's own home start brings up: its linked browser while
/// that still has a model (`has_model`), else what `choose` ([`home_choice`])
/// adopts or creates. Adoption does not ask whether the browser already is
/// another group's home: several groups may share one. Pure.
pub fn home_start(
    linked: Option<&str>,
    has_model: impl Fn(&str) -> bool,
    choose: impl FnOnce() -> HomeChoice,
) -> HomeChoice {
    match linked.filter(|uuid| has_model(uuid)) {
        Some(uuid) => HomeChoice::Adopt(uuid.to_string()),
        None => choose(),
    }
}

/// What a group's home start does with the browser that is now its home,
/// by that browser's [`RunState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeStartStep {
    /// Stopped: `Event::Start`; its `PublishEndpoint` reaches the group as a
    /// home group once it is ready.
    Start,
    /// Ready: its endpoint goes into the group's sessions at once (no
    /// `PublishEndpoint` comes for a group that adopts a ready browser).
    SetEndpoint(CdpEndpoint),
    /// Coming: its `PublishEndpoint` reaches the group when it is ready.
    AwaitEndpoint,
    /// Going: nothing (a doomed browser is nobody's home).
    Nothing,
}

/// [`HomeStartStep`] for a home in `state`. Pure.
pub fn home_start_step(state: RunState) -> HomeStartStep {
    match state {
        RunState::Stopped => HomeStartStep::Start,
        RunState::Ready(endpoint) => HomeStartStep::SetEndpoint(endpoint),
        RunState::Coming => HomeStartStep::AwaitEndpoint,
        RunState::Going => HomeStartStep::Nothing,
    }
}

/// The groups (by id, of `homes`: id and home) that lose browser `uuid` as
/// their home after its events: all of its home groups once it is gone
/// (`model` is `None`) or doomed, none while it lives on — a stopped
/// persistent home stays a home. The app clears their link and takes the
/// endpoint out of their sessions. Pure.
pub fn homes_lost(
    model: Option<&BrowserModel>,
    homes: &[(usize, Option<&str>)],
    uuid: &str,
) -> Vec<usize> {
    match model.is_none_or(BrowserModel::doomed) {
        true => homes
            .iter()
            .filter(|(_, home)| *home == Some(uuid))
            .map(|(id, _)| *id)
            .collect(),
        false => Vec::new(),
    }
}

/// The candidates [`home_choice`] looks at: every browser with a model,
/// sorted by uuid so the choice is deterministic. Pure.
pub fn home_candidates<'a>(
    models: impl IntoIterator<Item = (&'a String, &'a BrowserModel)>,
) -> Vec<HomeCandidate> {
    let mut candidates: Vec<HomeCandidate> = models
        .into_iter()
        .map(|(uuid, model)| HomeCandidate {
            uuid: uuid.clone(),
            name: model.id().name.clone(),
            persistent: matches!(model, BrowserModel::Persistent { .. }),
            doomed: model.doomed(),
        })
        .collect();
    candidates.sort_by(|a, b| a.uuid.cmp(&b.uuid));
    candidates
}

/// A stopped persistent browser in the `+` menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartEntry {
    pub uuid: String,
    pub name: String,
    /// The origin group's uuid.
    pub origin: Option<String>,
}

/// One section of the `+` menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartSection {
    pub label: String,
    pub entries: Vec<StartEntry>,
}

// sdlint: implements BrowserMenus
/// Stopped persistent browsers in sections by origin group, in sidebar
/// order (`groups` = `(uuid, name)`), then "No group" (origin `None` or not
/// a current group). A group is labelled by its name, "Unnamed group" if
/// that is empty. Inside a section: by name, then uuid. Empty sections are
/// omitted. Pure.
pub fn start_menu(entries: Vec<StartEntry>, groups: &[(String, String)]) -> Vec<StartSection> {
    let mut entries = entries;
    entries.sort_by(|a, b| (&a.name, &a.uuid).cmp(&(&b.name, &b.uuid)));
    let is_group = |origin: &Option<String>| {
        origin
            .as_ref()
            .is_some_and(|origin| groups.iter().any(|(uuid, _)| uuid == origin))
    };
    let by_group = groups.iter().map(|(uuid, name)| StartSection {
        label: if name.is_empty() {
            "Unnamed group".to_string()
        } else {
            name.clone()
        },
        entries: entries
            .iter()
            .filter(|e| e.origin.as_ref() == Some(uuid))
            .cloned()
            .collect(),
    });
    let no_group = StartSection {
        label: "No group".to_string(),
        entries: entries
            .iter()
            .filter(|e| !is_group(&e.origin))
            .cloned()
            .collect(),
    };
    by_group
        .chain(std::iter::once(no_group))
        .filter(|section| !section.entries.is_empty())
        .collect()
}

impl NameError {
    /// The line the name dialogs show under the entry.
    pub fn message(self) -> &'static str {
        match self {
            NameError::Empty => "Enter a name.",
            NameError::ControlChar => {
                "A name cannot hold tabs, line breaks or other control characters."
            }
            NameError::LeadingDash => "A name cannot start with \"-\".",
            NameError::Reserved => "\"list\" is reserved for `kabelsalat browser list`.",
            NameError::Taken => "Another browser already has this name.",
        }
    }
}

/// Every model's name but browser `except`'s: the `taken` of [`check_name`]
/// and [`auto_name`] (a rename passes the renamed browser's uuid). Pure.
pub fn taken_names<'a>(
    models: impl IntoIterator<Item = (&'a String, &'a BrowserModel)>,
    except: Option<&str>,
) -> Vec<&'a str> {
    models
        .into_iter()
        .filter(|(uuid, _)| Some(uuid.as_str()) != except)
        .map(|(_, model)| model.id().name.as_str())
        .collect()
}

/// The `+` menu's browsers: every model whose [`RunState`] is `Stopped`
/// (a stopped persistent browser), for [`start_menu`]. Pure.
pub fn start_entries<'a>(
    models: impl IntoIterator<Item = (&'a String, &'a BrowserModel)>,
) -> Vec<StartEntry> {
    models
        .into_iter()
        .filter(|(_, model)| model.run_state() == RunState::Stopped)
        .map(|(uuid, model)| StartEntry {
            uuid: uuid.clone(),
            name: model.id().name.clone(),
            origin: model.id().origin_group.clone(),
        })
        .collect()
}

/// Every browser as the CLI snapshot carries it: the browsers in the tab
/// strip in `strip` order (a uuid without a model is skipped), then the
/// other stopped ones in [`start_menu`] order (`groups` = `(uuid, name)` in
/// sidebar order), then any other (starting or doomed outside the strip) by
/// name, then uuid. Doomed browsers are included, as `Going`. Pure.
pub fn cli_browsers(
    models: &std::collections::HashMap<String, BrowserModel>,
    strip: &[String],
    groups: &[(String, String)],
) -> Vec<crate::cli::BrowserInfo> {
    let mut listed: Vec<String> = strip
        .iter()
        .filter(|uuid| models.contains_key(*uuid))
        .cloned()
        .collect();
    let stopped: Vec<String> = start_menu(start_entries(models), groups)
        .into_iter()
        .flat_map(|section| section.entries)
        .map(|entry| entry.uuid)
        .filter(|uuid| !listed.contains(uuid))
        .collect();
    listed.extend(stopped);
    let mut rest: Vec<(&String, &BrowserModel)> = models
        .iter()
        .filter(|(uuid, _)| !listed.contains(uuid))
        .collect();
    rest.sort_by(|(a, ma), (b, mb)| (&ma.id().name, a).cmp(&(&mb.id().name, b)));
    listed.extend(rest.into_iter().map(|(uuid, _)| uuid.clone()));
    listed
        .iter()
        .filter_map(|uuid| models.get(uuid).map(|model| (uuid, model)))
        .map(|(uuid, model)| crate::cli::BrowserInfo {
            uuid: uuid.clone(),
            name: model.id().name.clone(),
            origin: model.id().origin_group.clone(),
            persistent: match model {
                BrowserModel::Persistent { .. } => true,
                BrowserModel::Ephemeral { .. } => false,
            },
            run: match model.run_state() {
                RunState::Ready(endpoint) => crate::cli::BrowserRun::Ready(endpoint.url()),
                RunState::Coming => crate::cli::BrowserRun::Coming,
                RunState::Stopped => crate::cli::BrowserRun::Stopped,
                RunState::Going => crate::cli::BrowserRun::Going,
            },
        })
        .collect()
}

/// The entries of a stopped browser's `+` submenu after "Start": what the
/// tab menu would offer for `menu`, without "Close browser". Pure.
pub fn submenu_entries(menu: &Menu) -> Vec<MenuEntry> {
    MenuEntry::ALL
        .into_iter()
        .filter(|entry| *entry != MenuEntry::Close && entry.enabled(menu))
        .collect()
}

/// Whether `line` holds `keyword` as a whole word (no identifier character
/// right before or after it).
#[cfg(test)]
fn has_keyword(line: &str, keyword: &str) -> bool {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    line.match_indices(keyword).any(|(at, _)| {
        let before = line[..at].chars().next_back();
        let after = line[at + keyword.len()..].chars().next();
        !before.is_some_and(ident) && !after.is_some_and(ident)
    })
}

/// The violations of the lifecycle rules in `src`: every region between a
/// `// lifecycle:begin` and a `// lifecycle:end` line must not contain a
/// tuple match (`match (` or `match(`), `matches!`, `if let`, `while let` or
/// a let-chain (`&& let`), and no line of it that is not a `//` comment may
/// hold the keyword `if` or `else` (a whole word: plain `if`/`else`, every
/// `let … else`, also rustfmt's split one). A source without a region, or
/// with an unbalanced marker, is a violation too. Clippy rejects the
/// catch-all arms; this is a line-based tripwire for the rest, not a proof
/// (a keyword in a string literal counts, one after a trailing `//` too).
/// The needles are assembled from halves so this function never matches
/// itself.
#[cfg(test)]
pub(crate) fn lifecycle_violations(src: &str) -> Result<(), Vec<String>> {
    const BEGIN: &str = concat!("// lifecycle", ":begin");
    const END: &str = concat!("// lifecycle", ":end");
    const NEEDLES: [&str; 6] = [
        concat!("mat", "ch ("),
        concat!("mat", "ch("),
        concat!("mat", "ches!("),
        concat!("if l", "et "),
        concat!("while l", "et "),
        concat!("&& l", "et "),
    ];
    let mut violations = Vec::new();
    let mut regions = 0;
    let mut open: Option<usize> = None;
    for (index, line) in src.lines().enumerate() {
        let number = index + 1;
        let trimmed = line.trim();
        if trimmed == BEGIN {
            if open.is_some() {
                violations.push(format!("line {number}: nested {BEGIN}"));
            }
            open = Some(number);
        } else if trimmed == END {
            if open.take().is_none() {
                violations.push(format!("line {number}: {END} without {BEGIN}"));
            }
            regions += 1;
        } else if open.is_some() {
            let code = !trimmed.starts_with("//");
            let found: Vec<String> = NEEDLES
                .into_iter()
                .filter(|needle| line.contains(needle))
                .chain(
                    [concat!("i", "f"), concat!("el", "se")]
                        .into_iter()
                        .filter(|keyword| code && has_keyword(line, keyword)),
                )
                .map(|hit| format!("`{hit}`"))
                .collect();
            if !found.is_empty() {
                violations.push(format!("line {number}: {} in {trimmed}", found.join(", ")));
            }
        }
    }
    if let Some(number) = open {
        violations.push(format!("line {number}: {BEGIN} without {END}"));
    }
    if regions == 0 {
        violations.push(format!("no {BEGIN} … {END} region"));
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::fs;

    // --- phase 3: source check ----------------------------------------------

    const BEGIN: &str = concat!("// lifecycle", ":begin");
    const END: &str = concat!("// lifecycle", ":end");

    fn region(body: &str) -> String {
        format!("fn outside() {{}}\n{BEGIN}\n{body}\n{END}\nfn after() {{}}\n")
    }

    // sdlint: proves BrowserRunner "events run from one queue in a loop, never by recursion; an effect's result event is queued"
    // sdlint: proves the_lifecycle_fence
    #[test]
    fn drain_runs_effects_before_the_next_event_and_queues_their_results() {
        let mut log: Vec<String> = Vec::new();
        drain(
            &mut log,
            VecDeque::from([Event::Start]),
            vec![Effect::WriteMeta],
            &mut |log: &mut Vec<String>, effect, queue: &mut VecDeque<Event>| {
                log.push(format!("run {effect:?}"));
                if effect == Effect::WriteMeta {
                    queue.push_back(Event::Close);
                }
            },
            &mut |log: &mut Vec<String>, event, _: &mut VecDeque<Event>| {
                log.push(format!("step {event:?}"));
                let start = event == Event::Start;
                Some(start.then_some(Effect::RemoveDir).into_iter().collect())
            },
        );
        assert_eq!(
            log,
            ["run WriteMeta", "step Start", "run RemoveDir", "step Close"]
        );
        // A browser without a model ends the run: the rest is not stepped.
        let mut steps = 0;
        drain(
            &mut steps,
            VecDeque::from([Event::Start, Event::Close]),
            Vec::new(),
            &mut |_: &mut usize, _, _: &mut VecDeque<Event>| {},
            &mut |steps: &mut usize, _, _: &mut VecDeque<Event>| {
                *steps += 1;
                None
            },
        );
        assert_eq!(steps, 1);
    }

    // sdlint: proves BrowserRunner "events run from one queue in a loop, never by recursion; an effect's result event is queued"
    #[test]
    fn drain_takes_a_long_chain_of_events_without_recursion() {
        // Each step's effect queues the next event: a recursive executor
        // would need a stack frame per event and overflow long before the
        // end; the loop needs none.
        const CHAIN: usize = 1_000_000;
        let mut steps = 0usize;
        drain(
            &mut steps,
            VecDeque::from([Event::Start]),
            Vec::new(),
            &mut |steps: &mut usize, _, queue: &mut VecDeque<Event>| {
                if *steps < CHAIN {
                    queue.push_back(Event::Start);
                }
            },
            &mut |steps: &mut usize, _, _: &mut VecDeque<Event>| {
                *steps += 1;
                Some(vec![Effect::WriteMeta])
            },
        );
        assert_eq!(steps, CHAIN);
    }

    #[test]
    fn this_file_keeps_the_lifecycle_rules() {
        assert_eq!(lifecycle_violations(include_str!("browsers.rs")), Ok(()));
    }

    #[test]
    fn a_clean_region_has_no_violations() {
        assert_eq!(
            lifecycle_violations(&region("match x {\n    A => 1,\n    B => 2,\n}")),
            Ok(())
        );
    }

    #[test]
    fn a_source_without_markers_is_a_violation() {
        assert!(lifecycle_violations("fn main() {}\n").is_err());
        assert!(lifecycle_violations(&format!("{BEGIN}\nfn f() {{}}\n")).is_err());
        assert!(lifecycle_violations(&format!("fn f() {{}}\n{END}\n")).is_err());
        assert!(lifecycle_violations(&format!("{BEGIN}\n{BEGIN}\n{END}\n")).is_err());
    }

    #[test]
    fn every_needle_inside_a_region_is_a_violation() {
        // One violation per line, naming the needle it is there for.
        let bodies = [
            (concat!("    mat", "ch (a, b) {"), concat!("`mat", "ch (`")),
            (
                concat!("    mat", "ches!(x, A)"),
                concat!("`mat", "ches!(`"),
            ),
            (
                concat!("    if l", "et Some(x) = y {"),
                concat!("`if l", "et `"),
            ),
            (
                concat!("    while l", "et Some(x) = y {"),
                concat!("`while l", "et `"),
            ),
            (
                concat!("    l", "et Some(x) = y el", "se {"),
                concat!("`el", "se`"),
            ),
            (
                concat!("    if ready && l", "et Some(x) = y {"),
                concat!("`&& l", "et `"),
            ),
            (concat!("    mat", "ch(a, b) {"), concat!("`mat", "ch(`")),
            (concat!("    i", "f ready {"), concat!("`i", "f`")),
            (concat!("    x = i", "f ready"), concat!("`i", "f`")),
            (concat!("    } el", "se {"), concat!("`el", "se`")),
            (concat!("    }el", "se{"), concat!("`el", "se`")),
            (
                concat!("    l", "et Some(x) = y el", "se { return };"),
                concat!("`el", "se`"),
            ),
            // rustfmt's split let-else: the `else` line alone.
            (
                concat!("    let Some(x) = y\n    el", "se {"),
                concat!("`el", "se`"),
            ),
        ];
        for (body, needle) in bodies {
            let violations = lifecycle_violations(&region(body)).unwrap_err();
            assert_eq!(violations.len(), 1, "{body}: {violations:?}");
            assert!(violations[0].contains(needle), "{body}: {violations:?}");
        }
    }

    #[test]
    fn if_and_else_count_only_as_keywords_outside_comments() {
        let bodies = [
            concat!("    // i", "f this, el", "se that"),
            concat!("    /// i", "f this, el", "se that"),
            "    let diff = a - b;",
            "    let elsewhere = verify(x);",
            "    modified_if_needed(x);",
        ];
        for body in bodies {
            assert_eq!(lifecycle_violations(&region(body)), Ok(()), "{body}");
        }
    }

    #[test]
    fn needles_outside_the_region_are_allowed() {
        let src = format!(
            "{}\n{}",
            concat!("fn f() { if l", "et Some(x) = y {} }"),
            region("fn g() {}")
        );
        assert_eq!(lifecycle_violations(&src), Ok(()));
    }
    use std::path::PathBuf;

    /// A test directory, removed with everything in it when dropped.
    struct TempDir(PathBuf);

    impl std::ops::Deref for TempDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "kabelsalat-browsers-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    #[test]
    fn a_test_directory_is_removed_when_its_guard_drops() {
        let dir = temp_dir("guard");
        let path = dir.to_path_buf();
        fs::write(path.join("f"), "x").unwrap();
        drop(dir);
        assert!(!path.exists(), "{path:?} left behind");
    }

    fn proc_with(name: &str, pid: u32, argv: &[&str]) -> TempDir {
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

    // sdlint: proves ProcessLayer "an orphan counts only when its lock names this host and its command line names one of the browser's profile paths; orphans are ended at start-up within one shared grace"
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

    // sdlint: proves ProcessLayer "an orphan counts only when its lock names this host and its command line names one of the browser's profile paths; orphans are ended at start-up within one shared grace"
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

    // sdlint: proves StartupMaintenance "orphans are reaped, the migration and the sweep run before any spawn; a start asked for earlier is queued until maintenance is done"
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
        let state = temp_dir("meta-round-trip");
        let dir = browser_dir(&state, "u1");
        let m = meta("u1", "work", Some("g1"), Some("g1"));
        write_meta(&dir, &m).unwrap();
        assert_eq!(read_meta(&dir), MetaRead::Ok(m));
    }

    // sdlint: proves BrowserDirectory "meta.json is written atomically, with the directory created 0700, before profile/ exists; unknown fields are ignored on read and a meta this version did not create is never rewritten"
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
        let state = temp_dir("meta-variants");
        let dir = browser_dir(&state, "u1");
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

    // sdlint: proves BrowserDirectory "meta.json is written atomically, with the directory created 0700, before profile/ exists; unknown fields are ignored on read and a meta this version did not create is never rewritten"
    #[cfg(unix)]
    #[test]
    fn write_meta_creates_dir_0700_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let state = temp_dir("meta-0700");
        let dir = browser_dir(&state, "u1");
        write_meta(&dir, &meta("u1", "n", None, None)).unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert_eq!(names_in(&dir), vec!["meta.json".to_string()]);
    }

    #[test]
    fn write_meta_failing_after_the_temp_file_leaves_no_temp_file() {
        // A directory in meta.json's place makes the final rename fail, for
        // root too, after the temp file was written.
        let dir = temp_dir("meta-fails");
        fs::create_dir_all(meta_path(&dir).join("x")).unwrap();
        assert!(write_meta(&dir, &meta("u1", "n", None, None)).is_err());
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

    fn in_b1(name: &str) -> PathBuf {
        PathBuf::from("browser-profiles/b1").join(name)
    }

    /// The sweep of one browser directory `b1`; a readable meta names it.
    fn sweep_of(meta: MetaRead, children: &[&str]) -> Vec<SweepStep> {
        let meta = match meta {
            MetaRead::Ok(meta) => MetaRead::Ok(BrowserMeta {
                uuid: "b1".into(),
                ..meta
            }),
            other @ (MetaRead::Missing | MetaRead::Unreadable(_)) => other,
        };
        plan_sweep(&Scan {
            browsers: vec![entry("b1", meta, children)],
            old: vec![],
        })
    }

    fn persistent_saved() -> MetaRead {
        MetaRead::Ok(meta_with(Some(PersistenceMeta::Persistent {
            baseline: Baseline::Saved,
        })))
    }

    #[test]
    fn sweep_removes_a_meta_temp_file_left_alone_and_then_its_directory() {
        assert_eq!(
            sweep_of(MetaRead::Missing, &[".meta.json.tmp"]),
            vec![
                SweepStep::RemoveTree(in_b1(".meta.json.tmp")),
                SweepStep::RemoveEmptyDir(PathBuf::from("browser-profiles/b1")),
                old_root_rmdir(),
            ]
        );
        assert_eq!(
            sweep_of(MetaRead::Missing, &[".meta.json.tmp", "profile"]),
            vec![old_root_rmdir()]
        );
    }

    #[test]
    fn sweep_removes_copy_temporaries_of_persistent_and_phase_two_browsers() {
        for meta in [persistent_saved(), MetaRead::Ok(meta_with(None))] {
            assert_eq!(
                sweep_of(
                    meta,
                    &[
                        "baseline",
                        "baseline.tmp",
                        "meta.json",
                        "profile",
                        "profile.tmp"
                    ]
                ),
                vec![
                    SweepStep::RemoveTree(in_b1("baseline.tmp")),
                    SweepStep::RemoveTree(in_b1("profile.tmp")),
                    old_root_rmdir(),
                ]
            );
        }
    }

    // sdlint: proves StartupMaintenance "the sweep reads each directory's meta, never state.json: it removes trash, copy temporaries and the directories of ephemeral browsers, puts a lone .old back, and leaves unknown and unreadable metas wholly alone"
    #[test]
    fn sweep_renames_an_old_target_back_and_the_old_version_wins() {
        assert_eq!(
            sweep_of(
                persistent_saved(),
                &["baseline.old", "baseline.tmp", "meta.json", "profile"]
            ),
            vec![
                SweepStep::RemoveTree(in_b1("baseline.tmp")),
                SweepStep::Rename {
                    from: in_b1("baseline.old"),
                    to: in_b1("baseline"),
                },
                old_root_rmdir(),
            ]
        );
        assert_eq!(
            sweep_of(
                persistent_saved(),
                &["baseline", "meta.json", "profile.old"]
            ),
            vec![
                SweepStep::Rename {
                    from: in_b1("profile.old"),
                    to: in_b1("profile"),
                },
                old_root_rmdir(),
            ]
        );
    }

    #[test]
    fn sweep_removes_an_old_target_next_to_its_target() {
        assert_eq!(
            sweep_of(
                persistent_saved(),
                &[
                    "baseline",
                    "baseline.old",
                    "meta.json",
                    "profile",
                    "profile.old"
                ]
            ),
            vec![
                SweepStep::RemoveTree(in_b1("baseline.old")),
                SweepStep::RemoveTree(in_b1("profile.old")),
                old_root_rmdir(),
            ]
        );
    }

    // sdlint: proves StartupMaintenance "the sweep reads each directory's meta, never state.json: it removes trash, copy temporaries and the directories of ephemeral browsers, puts a lone .old back, and leaves unknown and unreadable metas wholly alone"
    #[test]
    fn sweep_removes_an_ephemeral_browser_instead_of_its_leftovers() {
        assert_eq!(
            sweep_of(
                MetaRead::Ok(meta_with(Some(PersistenceMeta::Ephemeral))),
                &["meta.json", "profile", "profile.old", "profile.tmp"]
            ),
            vec![
                SweepStep::RemoveEphemeral(PathBuf::from("browser-profiles/b1")),
                old_root_rmdir(),
            ]
        );
    }

    // sdlint: proves StartupMaintenance "the sweep reads each directory's meta, never state.json: it removes trash, copy temporaries and the directories of ephemeral browsers, puts a lone .old back, and leaves unknown and unreadable metas wholly alone"
    #[test]
    fn sweep_leaves_unknown_and_unreadable_metas_alone_even_with_tmp() {
        for meta in [
            MetaRead::Ok(meta_with(Some(PersistenceMeta::Unknown))),
            MetaRead::Unreadable("eof".into()),
            MetaRead::Missing,
        ] {
            assert_eq!(
                sweep_of(
                    meta.clone(),
                    &["baseline.old", "baseline.tmp", "meta.json", "profile.tmp"]
                ),
                vec![old_root_rmdir()],
                "{meta:?}"
            );
        }
    }

    #[test]
    fn leftover_names_inside_a_browser_directory() {
        assert_eq!(leftover("baseline.tmp"), Some(Leftover::CopyTemp));
        assert_eq!(leftover("profile.tmp"), Some(Leftover::CopyTemp));
        assert_eq!(leftover(".meta.json.tmp"), Some(Leftover::MetaTemp));
        assert_eq!(
            leftover("baseline.old"),
            Some(Leftover::Old { target: "baseline" })
        );
        assert_eq!(
            leftover("profile.old"),
            Some(Leftover::Old { target: "profile" })
        );
        for name in [
            "profile",
            "baseline",
            "meta.json",
            "x.tmp",
            "x.old",
            ".trash-a",
        ] {
            assert_eq!(leftover(name), None, "{name}");
        }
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
    fn migration_never_targets_a_directory_not_named_after_its_meta() {
        // A copy of a replay target under another name: its meta matches,
        // but a Rename to `n0` would land elsewhere.
        let groups = [group("g1", "work", None)];
        let scan = Scan {
            browsers: vec![entry(
                "copy",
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

    // sdlint: proves StartupMaintenance "the migration writes every meta first, then the links in one state write, then the renames; a crash or failure at any point is finished by the next start, and nothing is deleted"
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

    // sdlint: proves StartupMaintenance "a link to a missing, unreadable or model-less browser is cleared; links shared by several groups are kept; nothing is deleted for a link"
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
    fn links_to_browsers_without_a_model_are_cleared() {
        let browser = |name: &str, persistence| {
            let mut m = meta_with(persistence);
            m.uuid = name.into();
            entry(name, MetaRead::Ok(m), &["meta.json", "profile"])
        };
        let groups = [
            group("g1", "a", Some("eph")),
            group("g2", "b", Some("unknown")),
            group("g3", "c", Some("persistent")),
            group("g4", "d", Some("phase2")),
        ];
        let scan = Scan {
            browsers: vec![
                browser("eph", Some(PersistenceMeta::Ephemeral)),
                browser("unknown", Some(PersistenceMeta::Unknown)),
                browser(
                    "persistent",
                    Some(PersistenceMeta::Persistent {
                        baseline: Baseline::Saved,
                    }),
                ),
                browser("phase2", None),
            ],
            old: vec![],
        };
        assert_eq!(
            plan_links(&groups, &scan),
            vec!["g1".to_string(), "g2".to_string()]
        );
    }

    // sdlint: proves StartupMaintenance "a link to a missing, unreadable or model-less browser is cleared; links shared by several groups are kept; nothing is deleted for a link"
    #[test]
    fn a_browser_linked_by_two_groups_stays_linked_by_both() {
        // Several groups may share a home; only a link to a missing browser
        // (`gone`) is cleared.
        let groups = [
            group("g1", "a", Some("b2")),
            group("g2", "b", Some("b1")),
            group("g3", "c", Some("b1")),
            group("g4", "d", Some("b2")),
            group("g5", "e", Some("gone")),
        ];
        let scan = Scan {
            browsers: vec![
                entry(
                    "b1",
                    MetaRead::Ok(meta("b1", "n", None, None)),
                    &["meta.json"],
                ),
                entry(
                    "b2",
                    MetaRead::Ok(meta("b2", "m", None, None)),
                    &["meta.json"],
                ),
            ],
            old: vec![],
        };
        assert_eq!(plan_links(&groups, &scan), vec!["g5".to_string()]);
    }

    #[test]
    fn links_to_a_browser_whose_meta_names_another_uuid_or_to_trash_are_cleared() {
        let groups = [
            group("g1", "a", Some("b1")),
            group("g2", "b", Some(".trash-b2-1-0")),
        ];
        let scan = Scan {
            browsers: vec![
                entry(
                    "b1",
                    MetaRead::Ok(meta("someone-else", "n", None, None)),
                    &["meta.json", "profile"],
                ),
                entry(
                    ".trash-b2-1-0",
                    MetaRead::Ok(meta(".trash-b2-1-0", "n", None, None)),
                    &["meta.json", "profile"],
                ),
            ],
            old: vec![],
        };
        assert_eq!(
            plan_links(&groups, &scan),
            vec!["g1".to_string(), "g2".to_string()]
        );
    }

    // sdlint: proves meta_is_the_browsers_truth
    // sdlint: proves StartupMaintenance "unknown persistence kinds and unreadable metas are reported together in one notice and get no model"
    #[test]
    fn startup_models_loads_exactly_the_browsers_links_may_keep() {
        let p = |uuid: &str, persistence| {
            MetaRead::Ok(BrowserMeta {
                persistence,
                ..meta(uuid, "n", None, None)
            })
        };
        let saved = Some(PersistenceMeta::Persistent {
            baseline: Baseline::Saved,
        });
        let scan = Scan {
            browsers: vec![
                entry(".trash-t-1-0", p(".trash-t-1-0", None), &["profile"]),
                entry(
                    "eph",
                    p("eph", Some(PersistenceMeta::Ephemeral)),
                    &["profile"],
                ),
                entry(
                    "later",
                    p("later", Some(PersistenceMeta::Unknown)),
                    &["profile"],
                ),
                entry("missing", MetaRead::Missing, &["profile"]),
                entry("other", p("someone-else", None), &["profile"]),
                entry("phase2", p("phase2", None), &["profile"]),
                entry("saved", p("saved", saved), &["profile"]),
                entry("torn", MetaRead::Unreadable("eof".into()), &["profile"]),
            ],
            old: vec![],
        };
        let loaded: Vec<String> = startup_models(&scan)
            .models
            .iter()
            .map(|(model, _)| model.id().uuid.clone())
            .collect();
        let kept: Vec<String> = scan
            .browsers
            .iter()
            .filter(|entry| yields_model(entry))
            .map(|entry| entry.name.clone())
            .collect();
        assert_eq!(loaded, kept);
        assert_eq!(kept, vec!["phase2".to_string(), "saved".to_string()]);
    }

    #[test]
    fn a_browser_linked_by_two_groups_stays_linked_by_both_for_the_migration() {
        let groups = [
            group("g1", "a", Some("b1")),
            group("g2", "b", Some("b1")),
            group("g3", "c", Some("b1")),
        ];
        let scan = Scan {
            browsers: vec![entry(
                "b1",
                MetaRead::Ok(meta("b1", "n", None, None)),
                &["meta.json", "profile"],
            )],
            old: vec![],
        };
        assert_eq!(effective_links(&groups, &scan), groups.to_vec());
    }

    fn facts(profile: bool, profile_old: bool, old_dir: bool) -> StartFacts {
        StartFacts {
            profile,
            profile_old,
            old_dir,
        }
    }

    #[test]
    fn start_step_with_a_profile_spawns() {
        for profile_old in [false, true] {
            for old_dir in [false, true] {
                let f = facts(true, profile_old, old_dir);
                assert_eq!(start_step(Some("g"), f), StartStep::Spawn, "{f:?}");
                assert_eq!(start_step(None, f), StartStep::Spawn, "{f:?}");
            }
        }
    }

    #[test]
    fn start_step_without_profile_and_old_dir_gone_spawns_fresh() {
        assert_eq!(
            start_step(Some("g"), facts(false, false, false)),
            StartStep::Spawn
        );
    }

    #[test]
    fn start_step_without_profile_and_old_dir_present_renames_first() {
        assert_eq!(
            start_step(Some("g"), facts(false, false, true)),
            StartStep::RenameFirst {
                old: "g".to_string()
            }
        );
    }

    #[test]
    fn start_step_of_a_browser_never_migrated_spawns() {
        assert_eq!(
            start_step(None, facts(false, false, true)),
            StartStep::Spawn
        );
    }

    #[test]
    fn start_step_with_a_set_aside_profile_and_no_profile_restores_it() {
        for migrated_from in [None, Some("g")] {
            assert_eq!(
                start_step(migrated_from, facts(false, true, false)),
                StartStep::RestoreOld,
                "{migrated_from:?}"
            );
        }
    }

    #[test]
    fn start_step_prefers_restoring_profile_old_over_an_owed_migration_rename() {
        assert_eq!(
            start_step(Some("g"), facts(false, true, true)),
            StartStep::RestoreOld
        );
    }

    #[test]
    fn only_one_normal_component_is_a_valid_old_name() {
        let uuid = "0b9f6c1e-2d3a-4b5c-8d7e-1f2a3b4c5d6e";
        assert_eq!(valid_old_name(Some(uuid)), Some(uuid));
        for bad in ["../x", "a/b", "", ".", "..", "/abs", "a/", ".trash-g-1-0"] {
            assert_eq!(valid_old_name(Some(bad)), None, "{bad:?}");
        }
        assert_eq!(valid_old_name(None), None);
    }

    fn migrated_meta(from: &str, persistence: Option<PersistenceMeta>) -> MetaRead {
        MetaRead::Ok(BrowserMeta {
            persistence,
            ..meta("b1", "n", None, Some(from))
        })
    }

    // sdlint: proves BrowserDirectory "Delete completely of a browser still owed its migration rename also removes the owed old directory, whether it finishes at once or at exit, and keeps it while the browser directory itself could not be moved aside"
    #[test]
    fn delete_completely_also_removes_an_old_directory_still_owed_its_rename() {
        let meta = migrated_meta("g", None);
        assert_eq!(
            owed_old_dir(&meta, false, |d| d == "g"),
            Some(Path::new(OLD_ROOT).join("g"))
        );
    }

    #[test]
    fn delete_completely_leaves_an_old_directory_that_is_not_owed() {
        let owed = migrated_meta("g", None);
        // The browser has its profile: the old directory is not its own.
        assert_eq!(owed_old_dir(&owed, true, |_| true), None);
        // No old directory.
        assert_eq!(owed_old_dir(&owed, false, |_| false), None);
        // Never migrated, or a meta that cannot be read.
        assert_eq!(
            owed_old_dir(&MetaRead::Ok(meta("b1", "n", None, None)), false, |_| true),
            None
        );
        assert_eq!(owed_old_dir(&MetaRead::Missing, false, |_| true), None);
        assert_eq!(
            owed_old_dir(&MetaRead::Unreadable("x".into()), false, |_| true),
            None
        );
        // A `migrated_from` that is not one plain name is never joined.
        for bad in ["..", "../g", "a/b", ""] {
            assert_eq!(
                owed_old_dir(&migrated_meta(bad, None), false, |_| true),
                None,
                "{bad:?}"
            );
        }
    }

    // sdlint: proves BrowserDirectory "a directory is removed by a rename to trash first and a delete on a worker thread; a persistent browser whose directory could not be moved aside is reported with its path"
    #[test]
    fn a_persistent_browser_that_could_not_be_deleted_is_reported_with_its_directory() {
        let dir = Path::new("/s/browser-profiles/b1");
        for persistence in [
            None,
            Some(PersistenceMeta::Persistent {
                baseline: Baseline::None,
            }),
            Some(PersistenceMeta::Persistent {
                baseline: Baseline::Saved,
            }),
        ] {
            let meta = MetaRead::Ok(BrowserMeta {
                persistence: persistence.clone(),
                ..meta("b1", "n", None, None)
            });
            let text = delete_failure_notice(&meta, dir, "Permission denied")
                .unwrap_or_else(|| panic!("{persistence:?}: no notice"));
            assert!(text.contains("/s/browser-profiles/b1"), "{text}");
            assert!(text.contains("Permission denied"), "{text}");
        }
    }

    #[test]
    fn an_ephemeral_browser_that_could_not_be_deleted_stays_quiet() {
        let dir = Path::new("/s/browser-profiles/b1");
        for meta in [
            MetaRead::Ok(BrowserMeta {
                persistence: Some(PersistenceMeta::Ephemeral),
                ..meta("b1", "n", None, None)
            }),
            MetaRead::Missing,
            MetaRead::Unreadable("x".into()),
        ] {
            assert_eq!(delete_failure_notice(&meta, dir, "e"), None, "{meta:?}");
        }
    }

    #[test]
    fn a_failed_migration_rename_says_where_to_move_the_directory_by_hand() {
        let text = migration_failure_text(
            Path::new("/s/browsers/g"),
            Path::new("/s/browser-profiles/b1/profile"),
            "Invalid cross-device link (os error 18)",
        );
        assert!(text.contains("/s/browsers/g"), "{text}");
        assert!(text.contains("/s/browser-profiles/b1/profile"), "{text}");
        assert!(text.contains("by hand"), "{text}");
        assert!(text.contains("cross-device"), "{text}");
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

    // --- phase 3: lifecycle rows -------------------------------------------

    const T: Token = Token(1);
    const NEW: Token = Token(100);

    fn pinned() -> Identity {
        Identity {
            port: Some(9222),
            ..identity()
        }
    }

    fn e_model(id: Identity, life: EphemeralLife) -> BrowserModel {
        BrowserModel::Ephemeral { id, life }
    }

    fn p_model(id: Identity, baseline: Baseline, life: PersistentLife) -> BrowserModel {
        BrowserModel::Persistent { id, baseline, life }
    }

    /// `step` with a token source whose next token is [`NEW`].
    fn run(model: BrowserModel, event: Event) -> Outcome {
        model.step(event, &mut TokenSource { next: 100 })
    }

    fn stopping(then: AfterStop) -> PersistentLife {
        PersistentLife::Stopping { token: T, then }
    }

    fn copy_then(op: CopyOp, then: AfterCopy) -> AfterStop {
        AfterStop::Copy { op, then }
    }

    #[test]
    fn create_starts_a_new_ephemeral_browser() {
        let id = Identity {
            binary: None,
            port: None,
            ..identity()
        };
        let mut tokens = TokenSource { next: 100 };
        assert_eq!(
            BrowserModel::create(id.clone(), &mut tokens),
            (
                e_model(id, EphemeralLife::Starting { token: NEW }),
                vec![
                    Effect::WriteMeta,
                    Effect::Spawn {
                        token: NEW,
                        port: None,
                        binary: None,
                    },
                ],
            )
        );
    }

    // sdlint: proves BrowserLifecycle "a browser without an endpoint 10 s after its start is stopped with a notice and forgets its port; otherwise every spawn carries the session's port and the pinned binary"
    #[test]
    fn start_on_a_stopped_browser_spawns_with_a_new_token_its_port_and_binary() {
        let model = p_model(pinned(), Baseline::Saved, PersistentLife::Stopped);
        assert_eq!(
            run(model, Event::Start),
            (
                Some(p_model(
                    pinned(),
                    Baseline::Saved,
                    PersistentLife::Starting { token: NEW }
                )),
                vec![Effect::Spawn {
                    token: NEW,
                    port: Some(9222),
                    binary: Some("chromium".into()),
                }],
            )
        );
    }

    #[test]
    fn start_during_a_stop_turns_stay_into_restart() {
        for (from, to) in [
            (AfterStop::Stay, AfterStop::Restart),
            (
                copy_then(CopyOp::SaveBaseline, AfterCopy::Stay),
                copy_then(CopyOp::SaveBaseline, AfterCopy::Restart),
            ),
        ] {
            let model = p_model(pinned(), Baseline::None, stopping(from));
            assert_eq!(
                run(model, Event::Start),
                (
                    Some(p_model(pinned(), Baseline::None, stopping(to))),
                    vec![]
                )
            );
        }
    }

    #[test]
    fn start_during_a_save_turns_stay_into_restart() {
        let copying = |then| PersistentLife::Copying {
            op: CopyOp::SaveBaseline,
            then,
        };
        let model = p_model(pinned(), Baseline::None, copying(AfterCopy::Stay));
        assert_eq!(
            run(model, Event::Start),
            (
                Some(p_model(
                    pinned(),
                    Baseline::None,
                    copying(AfterCopy::Restart)
                )),
                vec![]
            )
        );
    }

    fn spawned(binary: &str) -> Event {
        Event::Spawned {
            token: T,
            binary: binary.into(),
        }
    }

    #[test]
    fn spawned_pins_the_first_binary() {
        let id = Identity {
            binary: None,
            ..identity()
        };
        let model = e_model(id, EphemeralLife::Starting { token: T });
        assert_eq!(
            run(model, spawned("chromium")),
            (
                Some(e_model(identity(), EphemeralLife::Starting { token: T })),
                vec![Effect::WriteMeta]
            )
        );
    }

    #[test]
    fn spawned_with_the_pinned_binary_changes_nothing() {
        let model = p_model(
            identity(),
            Baseline::None,
            PersistentLife::Starting { token: T },
        );
        assert_eq!(
            run(model.clone(), spawned("chromium")),
            (Some(model), vec![])
        );
    }

    #[test]
    fn spawned_with_another_binary_records_it_and_tells_the_user() {
        let model = p_model(
            identity(),
            Baseline::Saved,
            PersistentLife::Starting { token: T },
        );
        let id = Identity {
            binary: Some("google-chrome".into()),
            ..identity()
        };
        assert_eq!(
            run(model, spawned("google-chrome")),
            (
                Some(p_model(
                    id,
                    Baseline::Saved,
                    PersistentLife::Starting { token: T }
                )),
                vec![
                    Effect::WriteMeta,
                    Effect::Notice(Notice::BinaryChanged {
                        from: "chromium".into(),
                        to: "google-chrome".into(),
                    }),
                ]
            )
        );
    }

    fn spawn_failed() -> Event {
        Event::SpawnFailed {
            token: T,
            error: "no binary".into(),
        }
    }

    #[test]
    fn a_failed_spawn_stops_a_persistent_browser_with_a_notice() {
        let model = p_model(
            identity(),
            Baseline::None,
            PersistentLife::Starting { token: T },
        );
        assert_eq!(
            run(model, spawn_failed()),
            (
                Some(p_model(identity(), Baseline::None, PersistentLife::Stopped)),
                vec![Effect::Notice(Notice::SpawnFailed("no binary".into()))]
            )
        );
    }

    #[test]
    fn a_failed_spawn_removes_an_ephemeral_browser() {
        let model = e_model(identity(), EphemeralLife::Starting { token: T });
        assert_eq!(
            run(model, spawn_failed()),
            (
                None,
                vec![
                    Effect::RemoveDir,
                    Effect::Notice(Notice::SpawnFailed("no binary".into()))
                ]
            )
        );
    }

    #[test]
    fn cdp_ready_publishes_the_endpoint_and_records_its_port() {
        let model = e_model(identity(), EphemeralLife::Starting { token: T });
        let event = Event::CdpReady {
            token: T,
            endpoint: endpoint(9333),
        };
        let id = Identity {
            port: Some(9333),
            ..identity()
        };
        assert_eq!(
            run(model, event),
            (
                Some(e_model(
                    id,
                    EphemeralLife::Ready {
                        token: T,
                        endpoint: endpoint(9333)
                    }
                )),
                vec![Effect::PublishEndpoint]
            )
        );
    }

    // sdlint: proves BrowserLifecycle "a browser without an endpoint 10 s after its start is stopped with a notice and forgets its port; otherwise every spawn carries the session's port and the pinned binary"
    #[test]
    fn cdp_timeout_stops_the_browser_and_forgets_the_port() {
        let effects = vec![
            Effect::Stop { token: T },
            Effect::Notice(Notice::CdpTimeout),
        ];
        let model = p_model(
            pinned(),
            Baseline::Saved,
            PersistentLife::Starting { token: T },
        );
        assert_eq!(
            run(model, Event::CdpTimeout { token: T }),
            (
                Some(p_model(
                    identity(),
                    Baseline::Saved,
                    stopping(AfterStop::Stay)
                )),
                effects.clone()
            )
        );
        let model = e_model(pinned(), EphemeralLife::Starting { token: T });
        assert_eq!(
            run(model, Event::CdpTimeout { token: T }),
            (
                Some(e_model(identity(), EphemeralLife::Stopping { token: T })),
                effects
            )
        );
    }

    #[test]
    fn a_persistent_browser_that_dies_is_kept_stopped() {
        let model = p_model(
            pinned(),
            Baseline::None,
            PersistentLife::Ready {
                token: T,
                endpoint: endpoint(9222),
            },
        );
        assert_eq!(
            run(model, Event::Died { token: T }),
            (
                Some(p_model(pinned(), Baseline::None, PersistentLife::Stopped)),
                vec![Effect::UnpublishEndpoint]
            )
        );
    }

    #[test]
    fn an_ephemeral_browser_that_dies_is_removed() {
        let model = e_model(identity(), EphemeralLife::Starting { token: T });
        assert_eq!(
            run(model, Event::Died { token: T }),
            (None, vec![Effect::UnpublishEndpoint, Effect::RemoveDir])
        );
    }

    #[test]
    fn stopped_ends_a_persistent_stop_as_then_says() {
        let after = |then| {
            run(
                p_model(pinned(), Baseline::Saved, stopping(then)),
                Event::Stopped { token: T },
            )
        };
        assert_eq!(
            after(AfterStop::Stay),
            (
                Some(p_model(pinned(), Baseline::Saved, PersistentLife::Stopped)),
                vec![]
            )
        );
        assert_eq!(
            after(AfterStop::Restart),
            (
                Some(p_model(
                    pinned(),
                    Baseline::Saved,
                    PersistentLife::Starting { token: NEW }
                )),
                vec![Effect::Spawn {
                    token: NEW,
                    port: Some(9222),
                    binary: Some("chromium".into()),
                }]
            )
        );
        assert_eq!(after(AfterStop::Delete), (None, vec![Effect::RemoveDir]));
        assert_eq!(
            after(copy_then(CopyOp::ResetToBaseline, AfterCopy::Restart)),
            (
                Some(p_model(
                    pinned(),
                    Baseline::Saved,
                    PersistentLife::Copying {
                        op: CopyOp::ResetToBaseline,
                        then: AfterCopy::Restart,
                    }
                )),
                vec![Effect::Copy(CopyOp::ResetToBaseline)]
            )
        );
    }

    // sdlint: proves BrowserLifecycle "an ephemeral browser has no stopped state and never copies; stopping one ends it and removes its directory"
    #[test]
    fn an_ephemeral_browser_is_removed_once_stopped() {
        let model = e_model(identity(), EphemeralLife::Stopping { token: T });
        assert_eq!(
            run(model, Event::Stopped { token: T }),
            (None, vec![Effect::RemoveDir])
        );
    }

    fn copying(op: CopyOp, then: AfterCopy) -> PersistentLife {
        PersistentLife::Copying { op, then }
    }

    fn copy_failed() -> Event {
        Event::CopyDone {
            result: Err(CopyError("disk full".into())),
        }
    }

    fn ready() -> PersistentLife {
        PersistentLife::Ready {
            token: T,
            endpoint: endpoint(9222),
        }
    }

    fn e_ready() -> EphemeralLife {
        EphemeralLife::Ready {
            token: T,
            endpoint: endpoint(9222),
        }
    }

    fn spawn_new() -> Effect {
        Effect::Spawn {
            token: NEW,
            port: Some(9222),
            binary: Some("chromium".into()),
        }
    }

    // sdlint: proves EndpointFanOut "the endpoint stays the same across a save or reset restart within a session"
    #[test]
    fn a_save_records_the_baseline_and_restarts() {
        let model = p_model(
            pinned(),
            Baseline::None,
            copying(CopyOp::SaveBaseline, AfterCopy::Restart),
        );
        assert_eq!(
            run(model, Event::CopyDone { result: Ok(()) }),
            (
                Some(p_model(
                    pinned(),
                    Baseline::Saved,
                    PersistentLife::Starting { token: NEW }
                )),
                vec![Effect::WriteMeta, spawn_new()]
            )
        );
    }

    // sdlint: proves BrowserLifecycle "a copy runs only after a clean stop, never on an ephemeral browser, and never a reset without a saved baseline; the baseline changes only to saved, only by a successful save"
    #[test]
    fn a_failed_first_save_leaves_a_persistent_browser_without_baseline() {
        let notice = Effect::Notice(Notice::CopyFailed {
            op: CopyOp::SaveBaseline,
            error: "disk full".into(),
        });
        let model = |then| {
            p_model(
                pinned(),
                Baseline::None,
                copying(CopyOp::SaveBaseline, then),
            )
        };
        assert_eq!(
            run(model(AfterCopy::Restart), copy_failed()),
            (
                Some(p_model(
                    pinned(),
                    Baseline::None,
                    PersistentLife::Starting { token: NEW }
                )),
                vec![notice.clone(), spawn_new()]
            )
        );
        assert_eq!(
            run(model(AfterCopy::Stay), copy_failed()),
            (
                Some(p_model(pinned(), Baseline::None, PersistentLife::Stopped)),
                vec![notice]
            )
        );
    }

    #[test]
    fn a_reset_keeps_the_baseline_and_a_stopped_browser_stopped() {
        let model = p_model(
            pinned(),
            Baseline::Saved,
            copying(CopyOp::ResetToBaseline, AfterCopy::Stay),
        );
        assert_eq!(
            run(model, Event::CopyDone { result: Ok(()) }),
            (
                Some(p_model(pinned(), Baseline::Saved, PersistentLife::Stopped)),
                vec![]
            )
        );
    }

    #[test]
    fn a_copy_of_a_deleted_browser_removes_it_either_way() {
        for result in [Ok(()), Err(CopyError("disk full".into()))] {
            let model = p_model(
                pinned(),
                Baseline::None,
                copying(CopyOp::SaveBaseline, AfterCopy::Delete),
            );
            assert_eq!(
                run(model, Event::CopyDone { result }),
                (None, vec![Effect::RemoveDir])
            );
        }
    }

    // sdlint: proves BrowserLifecycle "an ephemeral browser has no stopped state and never copies; stopping one ends it and removes its directory"
    #[test]
    fn close_on_a_ready_ephemeral_browser_disposes_it() {
        let (model, effects) = run(e_model(pinned(), e_ready()), Event::Close);
        assert_eq!(
            (model.clone(), effects),
            (
                Some(e_model(pinned(), EphemeralLife::Stopping { token: T })),
                vec![Effect::UnpublishEndpoint, Effect::Stop { token: T }]
            )
        );
        assert!(doomed_by_spec(&model.unwrap()));
    }

    #[test]
    fn close_on_a_running_persistent_browser_keeps_it() {
        assert_eq!(
            run(p_model(pinned(), Baseline::None, ready()), Event::Close),
            (
                Some(p_model(pinned(), Baseline::None, stopping(AfterStop::Stay))),
                vec![Effect::UnpublishEndpoint, Effect::Stop { token: T }]
            )
        );
    }

    #[test]
    fn close_during_a_save_turns_restart_into_stay() {
        let save = CopyOp::SaveBaseline;
        for (from, to) in [
            (stopping(AfterStop::Restart), stopping(AfterStop::Stay)),
            (
                stopping(copy_then(save, AfterCopy::Restart)),
                stopping(copy_then(save, AfterCopy::Stay)),
            ),
            (
                copying(save, AfterCopy::Restart),
                copying(save, AfterCopy::Stay),
            ),
        ] {
            assert_eq!(
                run(p_model(pinned(), Baseline::None, from), Event::Close),
                (Some(p_model(pinned(), Baseline::None, to)), vec![])
            );
        }
    }

    #[test]
    fn save_baseline_on_a_stopped_browser_copies_at_once() {
        for baseline in [Baseline::None, Baseline::Saved] {
            let model = p_model(pinned(), baseline, PersistentLife::Stopped);
            assert_eq!(
                run(model, Event::SaveBaseline),
                (
                    Some(p_model(
                        pinned(),
                        baseline,
                        copying(CopyOp::SaveBaseline, AfterCopy::Stay)
                    )),
                    vec![Effect::Copy(CopyOp::SaveBaseline)]
                )
            );
        }
    }

    // sdlint: proves BrowserLifecycle "Save baseline turns an ephemeral browser persistent before its stop and copy, keeping uuid, port, binary and token, with the meta written first; a persistent browser never becomes ephemeral"
    #[test]
    fn save_baseline_makes_an_ephemeral_browser_persistent_before_the_copy() {
        let then = copy_then(CopyOp::SaveBaseline, AfterCopy::Restart);
        for life in [EphemeralLife::Starting { token: T }, e_ready()] {
            assert_eq!(
                run(e_model(pinned(), life), Event::SaveBaseline),
                (
                    Some(p_model(pinned(), Baseline::None, stopping(then.clone()))),
                    vec![
                        Effect::WriteMeta,
                        Effect::UnpublishEndpoint,
                        Effect::Stop { token: T }
                    ]
                )
            );
        }
    }

    #[test]
    fn save_baseline_on_a_running_persistent_browser_stops_it_first() {
        let then = copy_then(CopyOp::SaveBaseline, AfterCopy::Restart);
        assert_eq!(
            run(
                p_model(pinned(), Baseline::Saved, ready()),
                Event::SaveBaseline
            ),
            (
                Some(p_model(pinned(), Baseline::Saved, stopping(then))),
                vec![Effect::UnpublishEndpoint, Effect::Stop { token: T }]
            )
        );
    }

    #[test]
    fn reset_on_a_stopped_browser_with_baseline_copies_at_once() {
        let model = p_model(pinned(), Baseline::Saved, PersistentLife::Stopped);
        assert_eq!(
            run(model, Event::ResetToBaseline),
            (
                Some(p_model(
                    pinned(),
                    Baseline::Saved,
                    copying(CopyOp::ResetToBaseline, AfterCopy::Stay)
                )),
                vec![Effect::Copy(CopyOp::ResetToBaseline)]
            )
        );
    }

    #[test]
    fn reset_on_a_running_browser_with_baseline_stops_it_first() {
        let then = copy_then(CopyOp::ResetToBaseline, AfterCopy::Restart);
        let model = p_model(
            pinned(),
            Baseline::Saved,
            PersistentLife::Starting { token: T },
        );
        assert_eq!(
            run(model, Event::ResetToBaseline),
            (
                Some(p_model(pinned(), Baseline::Saved, stopping(then))),
                vec![Effect::UnpublishEndpoint, Effect::Stop { token: T }]
            )
        );
    }

    #[test]
    fn delete_on_a_stopped_browser_removes_it() {
        let model = p_model(pinned(), Baseline::Saved, PersistentLife::Stopped);
        assert_eq!(run(model, Event::Delete), (None, vec![Effect::RemoveDir]));
    }

    #[test]
    fn delete_on_a_running_browser_stops_it_for_good() {
        let effects = vec![Effect::UnpublishEndpoint, Effect::Stop { token: T }];
        assert_eq!(
            run(p_model(pinned(), Baseline::Saved, ready()), Event::Delete),
            (
                Some(p_model(
                    pinned(),
                    Baseline::Saved,
                    stopping(AfterStop::Delete)
                )),
                effects.clone()
            )
        );
        assert_eq!(
            run(e_model(pinned(), e_ready()), Event::Delete),
            (
                Some(e_model(pinned(), EphemeralLife::Stopping { token: T })),
                effects
            )
        );
    }

    #[test]
    fn delete_during_a_stop_or_a_copy_replaces_what_follows() {
        let save = CopyOp::SaveBaseline;
        for (from, to) in [
            (
                stopping(copy_then(save, AfterCopy::Restart)),
                stopping(AfterStop::Delete),
            ),
            (stopping(AfterStop::Stay), stopping(AfterStop::Delete)),
            (
                copying(save, AfterCopy::Restart),
                copying(save, AfterCopy::Delete),
            ),
        ] {
            assert_eq!(
                run(p_model(pinned(), Baseline::None, from), Event::Delete),
                (Some(p_model(pinned(), Baseline::None, to)), vec![])
            );
        }
    }

    fn unlinked() -> Identity {
        Identity {
            origin_group: None,
            ..pinned()
        }
    }

    #[test]
    fn origin_removed_on_a_stopped_browser_only_unlinks_it() {
        let model = p_model(pinned(), Baseline::Saved, PersistentLife::Stopped);
        assert_eq!(
            run(model, Event::OriginRemoved { keep: false }),
            (
                Some(p_model(
                    unlinked(),
                    Baseline::Saved,
                    PersistentLife::Stopped
                )),
                vec![Effect::WriteMeta]
            )
        );
    }

    #[test]
    fn origin_removed_unlinks_a_running_persistent_browser_and_closes_it() {
        assert_eq!(
            run(
                p_model(pinned(), Baseline::None, ready()),
                Event::OriginRemoved { keep: false }
            ),
            (
                Some(p_model(
                    unlinked(),
                    Baseline::None,
                    stopping(AfterStop::Stay)
                )),
                vec![
                    Effect::WriteMeta,
                    Effect::UnpublishEndpoint,
                    Effect::Stop { token: T }
                ]
            )
        );
    }

    #[test]
    fn origin_removed_during_a_save_unlinks_and_turns_restart_into_stay() {
        let save = CopyOp::SaveBaseline;
        for (from, to) in [
            (
                stopping(copy_then(save, AfterCopy::Restart)),
                stopping(copy_then(save, AfterCopy::Stay)),
            ),
            (
                copying(save, AfterCopy::Restart),
                copying(save, AfterCopy::Stay),
            ),
        ] {
            assert_eq!(
                run(
                    p_model(pinned(), Baseline::None, from),
                    Event::OriginRemoved { keep: false }
                ),
                (
                    Some(p_model(unlinked(), Baseline::None, to)),
                    vec![Effect::WriteMeta]
                )
            );
        }
    }

    #[test]
    fn origin_removed_deletes_an_ephemeral_browser() {
        assert_eq!(
            run(
                e_model(pinned(), e_ready()),
                Event::OriginRemoved { keep: false }
            ),
            (
                Some(e_model(pinned(), EphemeralLife::Stopping { token: T })),
                vec![Effect::UnpublishEndpoint, Effect::Stop { token: T }]
            )
        );
    }

    // --- phase 4: rename and kept origins -----------------------------------

    fn named(name: &str) -> Identity {
        Identity {
            name: name.into(),
            ..pinned()
        }
    }

    // sdlint: proves BrowserLifecycle "Rename changes only the name and writes the meta, and does nothing in a doomed state"
    #[test]
    fn rename_on_a_ready_browser_writes_the_meta() {
        assert_eq!(
            run(
                p_model(pinned(), Baseline::Saved, ready()),
                Event::Rename { name: "web".into() }
            ),
            (
                Some(p_model(named("web"), Baseline::Saved, ready())),
                vec![Effect::WriteMeta]
            )
        );
        assert_eq!(
            run(
                e_model(pinned(), e_ready()),
                Event::Rename { name: "web".into() }
            ),
            (
                Some(e_model(named("web"), e_ready())),
                vec![Effect::WriteMeta]
            )
        );
    }

    // sdlint: proves BrowserLifecycle "Rename changes only the name and writes the meta, and does nothing in a doomed state"
    #[test]
    fn rename_on_a_doomed_browser_is_ignored() {
        for model in [
            e_model(pinned(), EphemeralLife::Stopping { token: T }),
            p_model(pinned(), Baseline::None, stopping(AfterStop::Delete)),
            p_model(
                pinned(),
                Baseline::Saved,
                copying(CopyOp::ResetToBaseline, AfterCopy::Delete),
            ),
        ] {
            let event = Event::Rename { name: "web".into() };
            assert_eq!(run(model.clone(), event), (Some(model), vec![]));
        }
    }

    #[test]
    fn rename_to_the_same_name_is_ignored() {
        let model = p_model(pinned(), Baseline::None, PersistentLife::Stopped);
        let event = Event::Rename {
            name: pinned().name,
        };
        assert_eq!(run(model.clone(), event), (Some(model), vec![]));
    }

    // sdlint: proves BrowserLifecycle "OriginRemoved with keep only clears the origin and writes the meta; without keep it closes a persistent browser and deletes an ephemeral one; afterwards the origin is none or the browser is gone or doomed"
    #[test]
    fn origin_removed_kept_leaves_a_ready_ephemeral_browser_running_without_origin() {
        assert_eq!(
            run(
                e_model(pinned(), e_ready()),
                Event::OriginRemoved { keep: true }
            ),
            (
                Some(e_model(unlinked(), e_ready())),
                vec![Effect::WriteMeta]
            )
        );
    }

    #[test]
    fn origin_removed_kept_leaves_a_save_in_progress_alone() {
        let save = CopyOp::SaveBaseline;
        for life in [
            stopping(copy_then(save, AfterCopy::Restart)),
            copying(save, AfterCopy::Restart),
        ] {
            assert_eq!(
                run(
                    p_model(pinned(), Baseline::None, life.clone()),
                    Event::OriginRemoved { keep: true }
                ),
                (
                    Some(p_model(unlinked(), Baseline::None, life)),
                    vec![Effect::WriteMeta]
                )
            );
        }
    }

    // sdlint: proves BrowserLifecycle "OriginRemoved with keep only clears the origin and writes the meta; without keep it closes a persistent browser and deletes an ephemeral one; afterwards the origin is none or the browser is gone or doomed"
    #[test]
    fn origin_removed_not_kept_is_phase_three() {
        // Phase 3's `OriginRemoved`: a running persistent browser is
        // unlinked and closed, a running ephemeral one ends.
        assert_eq!(
            run(
                p_model(pinned(), Baseline::None, ready()),
                Event::OriginRemoved { keep: false }
            ),
            (
                Some(p_model(
                    unlinked(),
                    Baseline::None,
                    stopping(AfterStop::Stay)
                )),
                vec![
                    Effect::WriteMeta,
                    Effect::UnpublishEndpoint,
                    Effect::Stop { token: T }
                ]
            )
        );
        assert_eq!(
            run(
                e_model(pinned(), e_ready()),
                Event::OriginRemoved { keep: false }
            ),
            (
                Some(e_model(pinned(), EphemeralLife::Stopping { token: T })),
                vec![Effect::UnpublishEndpoint, Effect::Stop { token: T }]
            )
        );
    }

    // --- phase 3: lifecycle coverage -----------------------------------------

    // Each count below changes together with the index function beside it;
    // the offsets of the index functions are built from the counts, and the
    // coverage test asserts that the samples hit every index below each
    // count exactly once. It also asserts that every state `create`, `load`
    // or a `step` from a sample can produce has a sample of its shape
    // (`shape`: tokens, endpoint and identity aside), so a new reachable
    // state without a sample fails whatever index and counts it was given.
    // A variant nothing produces is not seen; nor is a new `Event` missing
    // from `events` while `EVENTS` is not bumped.

    /// The variants of `CopyOp`, as `op_index` numbers them.
    const OP_COUNT: usize = 2;
    /// The variants of `AfterCopy`, as `after_copy_index` numbers them.
    const AFTER_COPY_COUNT: usize = 3;
    /// `AfterStop` with every nested `Copy`, as `after_stop_index` numbers it.
    const AFTER_STOP_COUNT: usize = 3 + OP_COUNT * AFTER_COPY_COUNT;
    /// `EphemeralLife`, as `state_index` numbers it.
    const E_LIFE_COUNT: usize = 3;
    /// `PersistentLife` with every nested `then`, as `state_index` numbers it:
    /// Stopped, Starting, Ready, the `Stopping`s, the `Copying`s.
    const P_LIFE_COUNT: usize = 3 + AFTER_STOP_COUNT + OP_COUNT * AFTER_COPY_COUNT;
    /// `Baseline`, as `state_index` numbers it.
    const BASELINE_COUNT: usize = 2;
    /// Ephemeral first, then persistent baseline × life.
    const STATES: usize = E_LIFE_COUNT + BASELINE_COUNT * P_LIFE_COUNT;
    /// `CopyDone` counts twice, `Ok` and `Err`; changes with `event_index`.
    const EVENTS: usize = 16;

    fn op_index(op: CopyOp) -> usize {
        match op {
            CopyOp::SaveBaseline => 0,
            CopyOp::ResetToBaseline => 1,
        }
    }

    fn after_copy_index(then: &AfterCopy) -> usize {
        match then {
            AfterCopy::Restart => 0,
            AfterCopy::Stay => 1,
            AfterCopy::Delete => 2,
        }
    }

    fn after_stop_index(then: &AfterStop) -> usize {
        match then {
            AfterStop::Stay => 0,
            AfterStop::Restart => 1,
            AfterStop::Delete => 2,
            AfterStop::Copy { op, then } => {
                3 + AFTER_COPY_COUNT * op_index(*op) + after_copy_index(then)
            }
        }
    }

    fn state_index(model: &BrowserModel) -> usize {
        match model {
            BrowserModel::Ephemeral { life, .. } => match life {
                EphemeralLife::Starting { .. } => 0,
                EphemeralLife::Ready { .. } => 1,
                EphemeralLife::Stopping { .. } => 2,
            },
            BrowserModel::Persistent { baseline, life, .. } => {
                let baseline = match baseline {
                    Baseline::None => 0,
                    Baseline::Saved => P_LIFE_COUNT,
                };
                let life = match life {
                    PersistentLife::Stopped => 0,
                    PersistentLife::Starting { .. } => 1,
                    PersistentLife::Ready { .. } => 2,
                    PersistentLife::Stopping { then, .. } => 3 + after_stop_index(then),
                    PersistentLife::Copying { op, then } => {
                        3 + AFTER_STOP_COUNT
                            + AFTER_COPY_COUNT * op_index(*op)
                            + after_copy_index(then)
                    }
                };
                E_LIFE_COUNT + baseline + life
            }
        }
    }

    fn event_index(event: &Event) -> usize {
        match event {
            Event::Start => 0,
            Event::Spawned { .. } => 1,
            Event::SpawnFailed { .. } => 2,
            Event::CdpReady { .. } => 3,
            Event::CdpTimeout { .. } => 4,
            Event::Died { .. } => 5,
            Event::Stopped { .. } => 6,
            Event::CopyDone { result } => match result {
                Ok(()) => 7,
                Err(CopyError(_)) => 8,
            },
            Event::Close => 9,
            Event::SaveBaseline => 10,
            Event::ResetToBaseline => 11,
            Event::Delete => 12,
            Event::OriginRemoved { keep } => match keep {
                false => 13,
                true => 14,
            },
            Event::Rename { .. } => 15,
        }
    }

    const OPS: [CopyOp; 2] = [CopyOp::SaveBaseline, CopyOp::ResetToBaseline];
    const AFTER_COPY: [AfterCopy; 3] = [AfterCopy::Restart, AfterCopy::Stay, AfterCopy::Delete];

    fn every_after_stop() -> Vec<AfterStop> {
        let mut all = vec![AfterStop::Stay, AfterStop::Restart, AfterStop::Delete];
        for op in OPS {
            for then in AFTER_COPY {
                all.push(AfterStop::Copy { op, then });
            }
        }
        all
    }

    fn endpoint(port: u16) -> CdpEndpoint {
        CdpEndpoint {
            port,
            browser_ws_path: format!("/devtools/browser/{port}"),
        }
    }

    /// One model per state index, each with a token of its own.
    fn samples(id: &Identity, tokens: &mut TokenSource) -> Vec<BrowserModel> {
        let ephemeral = |life| BrowserModel::Ephemeral {
            id: id.clone(),
            life,
        };
        let mut all = vec![
            ephemeral(EphemeralLife::Starting {
                token: tokens.next(),
            }),
            ephemeral(EphemeralLife::Ready {
                token: tokens.next(),
                endpoint: endpoint(9222),
            }),
            ephemeral(EphemeralLife::Stopping {
                token: tokens.next(),
            }),
        ];
        for baseline in [Baseline::None, Baseline::Saved] {
            let mut lives = vec![
                PersistentLife::Stopped,
                PersistentLife::Starting {
                    token: tokens.next(),
                },
                PersistentLife::Ready {
                    token: tokens.next(),
                    endpoint: endpoint(9222),
                },
            ];
            for then in every_after_stop() {
                lives.push(PersistentLife::Stopping {
                    token: tokens.next(),
                    then,
                });
            }
            for op in OPS {
                for then in AFTER_COPY {
                    lives.push(PersistentLife::Copying { op, then });
                }
            }
            for life in lives {
                all.push(BrowserModel::Persistent {
                    id: id.clone(),
                    baseline,
                    life,
                });
            }
        }
        all
    }

    /// `model` with its tokens, endpoint and identity replaced by fixed
    /// ones: what makes it a state of the tables, and nothing else.
    fn shape(model: &BrowserModel) -> BrowserModel {
        let token = Token(0);
        match model.clone() {
            BrowserModel::Ephemeral { life, .. } => BrowserModel::Ephemeral {
                id: pinned(),
                life: match life {
                    EphemeralLife::Starting { .. } => EphemeralLife::Starting { token },
                    EphemeralLife::Ready { .. } => EphemeralLife::Ready {
                        token,
                        endpoint: endpoint(0),
                    },
                    EphemeralLife::Stopping { .. } => EphemeralLife::Stopping { token },
                },
            },
            BrowserModel::Persistent { baseline, life, .. } => BrowserModel::Persistent {
                id: pinned(),
                baseline,
                life: match life {
                    PersistentLife::Stopped => PersistentLife::Stopped,
                    PersistentLife::Starting { .. } => PersistentLife::Starting { token },
                    PersistentLife::Ready { .. } => PersistentLife::Ready {
                        token,
                        endpoint: endpoint(0),
                    },
                    PersistentLife::Stopping { then, .. } => {
                        PersistentLife::Stopping { token, then }
                    }
                    PersistentLife::Copying { op, then } => PersistentLife::Copying { op, then },
                },
            },
        }
    }

    /// Every event, with `token` in the token events.
    fn events(token: Token) -> Vec<Event> {
        vec![
            Event::Start,
            Event::Spawned {
                token,
                binary: "chromium".into(),
            },
            Event::Spawned {
                token,
                binary: "google-chrome".into(),
            },
            Event::SpawnFailed {
                token,
                error: "no binary".into(),
            },
            Event::CdpReady {
                token,
                endpoint: endpoint(9333),
            },
            Event::CdpTimeout { token },
            Event::Died { token },
            Event::Stopped { token },
            Event::CopyDone { result: Ok(()) },
            Event::CopyDone {
                result: Err(CopyError("disk full".into())),
            },
            Event::Close,
            Event::SaveBaseline,
            Event::ResetToBaseline,
            Event::Delete,
            Event::OriginRemoved { keep: false },
            Event::OriginRemoved { keep: true },
            Event::Rename {
                name: "renamed".into(),
            },
            // The samples' own name: a rename to the same name.
            Event::Rename {
                name: pinned().name,
            },
        ]
    }

    fn model_token(model: &BrowserModel) -> Option<Token> {
        match model {
            BrowserModel::Ephemeral { life, .. } => match life {
                EphemeralLife::Starting { token }
                | EphemeralLife::Ready { token, .. }
                | EphemeralLife::Stopping { token } => Some(*token),
            },
            BrowserModel::Persistent { life, .. } => match life {
                PersistentLife::Starting { token }
                | PersistentLife::Ready { token, .. }
                | PersistentLife::Stopping { token, .. } => Some(*token),
                PersistentLife::Stopped | PersistentLife::Copying { .. } => None,
            },
        }
    }

    fn event_token(event: &Event) -> Option<Token> {
        match event {
            Event::Spawned { token, .. }
            | Event::SpawnFailed { token, .. }
            | Event::CdpReady { token, .. }
            | Event::CdpTimeout { token }
            | Event::Died { token }
            | Event::Stopped { token } => Some(*token),
            Event::Start
            | Event::CopyDone { .. }
            | Event::Close
            | Event::SaveBaseline
            | Event::ResetToBaseline
            | Event::Delete
            | Event::OriginRemoved { .. }
            | Event::Rename { .. } => None,
        }
    }

    type Outcome = (Option<BrowserModel>, Vec<Effect>);

    /// The transition tables of the spec, column by column (state first,
    /// then event), written from the tables and not from `step`. `None`: the
    /// cell is `—`. `fresh` is the token a `Spawn` must carry.
    // The phase-4 rows fall through to the per-life tables with a `_` arm.
    #[allow(clippy::wildcard_enum_match_arm)]
    fn expected(model: &BrowserModel, event: &Event, fresh: Token) -> Outcome {
        let unchanged = (Some(model.clone()), Vec::new());
        if let Some(token) = event_token(event)
            && model_token(model) != Some(token)
        {
            return unchanged;
        }
        // Phase 4: rows the same for every state but the doomed ones.
        let doomed = doomed_by_spec(model);
        let relabelled = |change: &dyn Fn(&mut Identity)| {
            let mut after = model.clone();
            match &mut after {
                BrowserModel::Ephemeral { id, .. } | BrowserModel::Persistent { id, .. } => {
                    change(id)
                }
            }
            (Some(after), vec![Effect::WriteMeta])
        };
        match event {
            Event::Rename { name } => {
                return if doomed || model.id().name == *name {
                    unchanged
                } else {
                    relabelled(&|id| id.name = name.clone())
                };
            }
            Event::OriginRemoved { keep: true } => {
                let ephemeral_stopping = matches!(
                    model,
                    BrowserModel::Ephemeral {
                        life: EphemeralLife::Stopping { .. },
                        ..
                    }
                );
                return if ephemeral_stopping {
                    unchanged
                } else {
                    relabelled(&|id| id.origin_group = None)
                };
            }
            _ => {}
        }
        let cell = match model.clone() {
            BrowserModel::Ephemeral { id, life } => expected_ephemeral(id, life, event),
            BrowserModel::Persistent { id, baseline, life } => {
                expected_persistent(id, baseline, life, event, fresh)
            }
        };
        cell.unwrap_or(unchanged)
    }

    fn eph(id: Identity, life: EphemeralLife) -> Option<BrowserModel> {
        Some(BrowserModel::Ephemeral { id, life })
    }

    fn per(id: Identity, baseline: Baseline, life: PersistentLife) -> Option<BrowserModel> {
        Some(BrowserModel::Persistent { id, baseline, life })
    }

    /// `Spawned` in `Starting`: the new identity and its effects.
    fn record_binary(mut id: Identity, binary: &str) -> (Identity, Vec<Effect>) {
        let effects = match id.binary.as_deref() {
            None => vec![Effect::WriteMeta],
            Some(pinned) if pinned == binary => vec![],
            Some(pinned) => vec![
                Effect::WriteMeta,
                Effect::Notice(Notice::BinaryChanged {
                    from: pinned.into(),
                    to: binary.into(),
                }),
            ],
        };
        id.binary = Some(binary.into());
        (id, effects)
    }

    // The `—` cells are the fallback arm here: the expectation is test code,
    // outside the lifecycle region, and `event_index` keeps it exhaustive.
    #[allow(clippy::wildcard_enum_match_arm)]
    fn expected_ephemeral(id: Identity, life: EphemeralLife, event: &Event) -> Option<Outcome> {
        let stopping = |id: Identity, token| {
            (
                eph(id, EphemeralLife::Stopping { token }),
                vec![Effect::UnpublishEndpoint, Effect::Stop { token }],
            )
        };
        // `Ready` behaves as `Starting` for these events.
        let starting_or_ready = |id: Identity, token: Token| match event {
            Event::Died { .. } => Some((None, vec![Effect::UnpublishEndpoint, Effect::RemoveDir])),
            Event::Close | Event::Delete | Event::OriginRemoved { keep: false } => {
                Some(stopping(id, token))
            }
            Event::SaveBaseline => Some((
                per(
                    id,
                    Baseline::None,
                    PersistentLife::Stopping {
                        token,
                        then: AfterStop::Copy {
                            op: CopyOp::SaveBaseline,
                            then: AfterCopy::Restart,
                        },
                    },
                ),
                vec![
                    Effect::WriteMeta,
                    Effect::UnpublishEndpoint,
                    Effect::Stop { token },
                ],
            )),
            _ => None,
        };
        match (life, event) {
            (EphemeralLife::Starting { token }, Event::Spawned { binary, .. }) => {
                let (id, effects) = record_binary(id, binary);
                Some((eph(id, EphemeralLife::Starting { token }), effects))
            }
            (EphemeralLife::Starting { .. }, Event::SpawnFailed { error, .. }) => Some((
                None,
                vec![
                    Effect::RemoveDir,
                    Effect::Notice(Notice::SpawnFailed(error.clone())),
                ],
            )),
            (EphemeralLife::Starting { token }, Event::CdpReady { endpoint, .. }) => {
                let id = Identity {
                    port: Some(endpoint.port),
                    ..id
                };
                let life = EphemeralLife::Ready {
                    token,
                    endpoint: endpoint.clone(),
                };
                Some((eph(id, life), vec![Effect::PublishEndpoint]))
            }
            (EphemeralLife::Starting { token }, Event::CdpTimeout { .. }) => {
                let id = Identity { port: None, ..id };
                Some((
                    eph(id, EphemeralLife::Stopping { token }),
                    vec![Effect::Stop { token }, Effect::Notice(Notice::CdpTimeout)],
                ))
            }
            (EphemeralLife::Starting { token }, _) | (EphemeralLife::Ready { token, .. }, _) => {
                starting_or_ready(id, token)
            }
            (EphemeralLife::Stopping { .. }, Event::Stopped { .. }) => {
                Some((None, vec![Effect::RemoveDir]))
            }
            (EphemeralLife::Stopping { .. }, _) => None,
        }
    }

    // The `—` cells are the fallback arm here: the expectation is test code,
    // outside the lifecycle region, and `event_index` keeps it exhaustive.
    #[allow(clippy::wildcard_enum_match_arm)]
    fn expected_persistent(
        id: Identity,
        baseline: Baseline,
        life: PersistentLife,
        event: &Event,
        fresh: Token,
    ) -> Option<Outcome> {
        let spawn = |id: &Identity| Effect::Spawn {
            token: fresh,
            port: id.port,
            binary: id.binary.clone(),
        };
        let unlinked = |id: &Identity| Identity {
            origin_group: None,
            ..id.clone()
        };
        let stop_into = |id: Identity, token, then, mut effects: Vec<Effect>| {
            effects.extend([Effect::UnpublishEndpoint, Effect::Stop { token }]);
            (
                per(id, baseline, PersistentLife::Stopping { token, then }),
                effects,
            )
        };
        let save_then = |then| AfterStop::Copy {
            op: CopyOp::SaveBaseline,
            then,
        };
        match life {
            PersistentLife::Stopped => match event {
                Event::Start => Some((
                    per(
                        id.clone(),
                        baseline,
                        PersistentLife::Starting { token: fresh },
                    ),
                    vec![spawn(&id)],
                )),
                Event::SaveBaseline => Some((
                    per(
                        id,
                        baseline,
                        PersistentLife::Copying {
                            op: CopyOp::SaveBaseline,
                            then: AfterCopy::Stay,
                        },
                    ),
                    vec![Effect::Copy(CopyOp::SaveBaseline)],
                )),
                Event::ResetToBaseline if baseline == Baseline::Saved => Some((
                    per(
                        id,
                        baseline,
                        PersistentLife::Copying {
                            op: CopyOp::ResetToBaseline,
                            then: AfterCopy::Stay,
                        },
                    ),
                    vec![Effect::Copy(CopyOp::ResetToBaseline)],
                )),
                Event::Delete => Some((None, vec![Effect::RemoveDir])),
                Event::OriginRemoved { keep: false } => Some((
                    per(unlinked(&id), baseline, PersistentLife::Stopped),
                    vec![Effect::WriteMeta],
                )),
                _ => None,
            },
            PersistentLife::Starting { token } | PersistentLife::Ready { token, .. } => {
                let was_starting = is_starting_life(&life);
                match event {
                    Event::Spawned { binary, .. } if was_starting => {
                        let (id, effects) = record_binary(id, binary);
                        Some((
                            per(id, baseline, PersistentLife::Starting { token }),
                            effects,
                        ))
                    }
                    Event::SpawnFailed { error, .. } if was_starting => Some((
                        per(id, baseline, PersistentLife::Stopped),
                        vec![Effect::Notice(Notice::SpawnFailed(error.clone()))],
                    )),
                    Event::CdpReady { endpoint, .. } if was_starting => Some((
                        per(
                            Identity {
                                port: Some(endpoint.port),
                                ..id
                            },
                            baseline,
                            PersistentLife::Ready {
                                token,
                                endpoint: endpoint.clone(),
                            },
                        ),
                        vec![Effect::PublishEndpoint],
                    )),
                    Event::CdpTimeout { .. } if was_starting => Some((
                        per(
                            Identity { port: None, ..id },
                            baseline,
                            PersistentLife::Stopping {
                                token,
                                then: AfterStop::Stay,
                            },
                        ),
                        vec![Effect::Stop { token }, Effect::Notice(Notice::CdpTimeout)],
                    )),
                    Event::Died { .. } => Some((
                        per(id, baseline, PersistentLife::Stopped),
                        vec![Effect::UnpublishEndpoint],
                    )),
                    Event::Close => Some(stop_into(id, token, AfterStop::Stay, vec![])),
                    Event::SaveBaseline => {
                        Some(stop_into(id, token, save_then(AfterCopy::Restart), vec![]))
                    }
                    Event::ResetToBaseline if baseline == Baseline::Saved => Some(stop_into(
                        id,
                        token,
                        AfterStop::Copy {
                            op: CopyOp::ResetToBaseline,
                            then: AfterCopy::Restart,
                        },
                        vec![],
                    )),
                    Event::Delete => Some(stop_into(id, token, AfterStop::Delete, vec![])),
                    Event::OriginRemoved { keep: false } => Some(stop_into(
                        unlinked(&id),
                        token,
                        AfterStop::Stay,
                        vec![Effect::WriteMeta],
                    )),
                    _ => None,
                }
            }
            PersistentLife::Stopping { token, then } => {
                let stopping =
                    |id, then| per(id, baseline, PersistentLife::Stopping { token, then });
                let closed = match &then {
                    AfterStop::Restart => AfterStop::Stay,
                    AfterStop::Copy {
                        op,
                        then: AfterCopy::Restart,
                    } => AfterStop::Copy {
                        op: *op,
                        then: AfterCopy::Stay,
                    },
                    _ => then.clone(),
                };
                match event {
                    Event::Start => match &then {
                        AfterStop::Stay => Some((stopping(id, AfterStop::Restart), vec![])),
                        AfterStop::Copy {
                            op,
                            then: AfterCopy::Stay,
                        } => Some((
                            stopping(
                                id,
                                AfterStop::Copy {
                                    op: *op,
                                    then: AfterCopy::Restart,
                                },
                            ),
                            vec![],
                        )),
                        _ => None,
                    },
                    Event::Stopped { .. } => Some(match then {
                        AfterStop::Stay => (per(id, baseline, PersistentLife::Stopped), vec![]),
                        AfterStop::Restart => (
                            per(
                                id.clone(),
                                baseline,
                                PersistentLife::Starting { token: fresh },
                            ),
                            vec![spawn(&id)],
                        ),
                        AfterStop::Delete => (None, vec![Effect::RemoveDir]),
                        AfterStop::Copy { op, then } => (
                            per(id, baseline, PersistentLife::Copying { op, then }),
                            vec![Effect::Copy(op)],
                        ),
                    }),
                    Event::Close => Some((stopping(id, closed), vec![])),
                    Event::Delete => Some((stopping(id, AfterStop::Delete), vec![])),
                    Event::OriginRemoved { keep: false } => {
                        Some((stopping(unlinked(&id), closed), vec![Effect::WriteMeta]))
                    }
                    _ => None,
                }
            }
            PersistentLife::Copying { op, then } => {
                let copying =
                    |id, baseline, then| per(id, baseline, PersistentLife::Copying { op, then });
                let closed = match then {
                    AfterCopy::Restart => AfterCopy::Stay,
                    AfterCopy::Stay | AfterCopy::Delete => then.clone(),
                };
                match event {
                    Event::Start => match then {
                        AfterCopy::Stay => {
                            Some((copying(id, baseline, AfterCopy::Restart), vec![]))
                        }
                        _ => None,
                    },
                    Event::CopyDone { result } => {
                        let saved = result.is_ok() && op == CopyOp::SaveBaseline;
                        let new_baseline = if saved { Baseline::Saved } else { baseline };
                        let mut effects = Vec::new();
                        if saved && then != AfterCopy::Delete {
                            effects.push(Effect::WriteMeta);
                        }
                        if let Err(CopyError(error)) = result
                            && then != AfterCopy::Delete
                        {
                            effects.push(Effect::Notice(Notice::CopyFailed {
                                op,
                                error: error.clone(),
                            }));
                        }
                        Some(match then {
                            AfterCopy::Restart => {
                                effects.push(spawn(&id));
                                (
                                    per(
                                        id,
                                        new_baseline,
                                        PersistentLife::Starting { token: fresh },
                                    ),
                                    effects,
                                )
                            }
                            AfterCopy::Stay => {
                                (per(id, new_baseline, PersistentLife::Stopped), effects)
                            }
                            AfterCopy::Delete => (None, vec![Effect::RemoveDir]),
                        })
                    }
                    Event::Close => Some((copying(id, baseline, closed), vec![])),
                    Event::Delete => Some((copying(id, baseline, AfterCopy::Delete), vec![])),
                    Event::OriginRemoved { keep: false } => Some((
                        copying(unlinked(&id), baseline, closed),
                        vec![Effect::WriteMeta],
                    )),
                    _ => None,
                }
            }
        }
    }

    fn is_starting_life(life: &PersistentLife) -> bool {
        matches!(life, PersistentLife::Starting { .. })
    }

    fn is_persistent(model: &BrowserModel) -> bool {
        matches!(model, BrowserModel::Persistent { .. })
    }

    fn baseline_of(model: &BrowserModel) -> Option<Baseline> {
        match model {
            BrowserModel::Persistent { baseline, .. } => Some(*baseline),
            BrowserModel::Ephemeral { .. } => None,
        }
    }

    /// The representable state no step produces from a reachable one.
    fn resets_without_baseline(model: &BrowserModel) -> bool {
        matches!(
            model,
            BrowserModel::Persistent {
                baseline: Baseline::None,
                life: PersistentLife::Copying {
                    op: CopyOp::ResetToBaseline,
                    ..
                } | PersistentLife::Stopping {
                    then: AfterStop::Copy {
                        op: CopyOp::ResetToBaseline,
                        ..
                    },
                    ..
                },
                ..
            }
        )
    }

    fn is_starting(model: &BrowserModel) -> Option<Token> {
        match model {
            BrowserModel::Ephemeral {
                life: EphemeralLife::Starting { token },
                ..
            }
            | BrowserModel::Persistent {
                life: PersistentLife::Starting { token },
                ..
            } => Some(*token),
            BrowserModel::Ephemeral { .. } | BrowserModel::Persistent { .. } => None,
        }
    }

    fn is_stopping(model: &BrowserModel) -> Option<Token> {
        match model {
            BrowserModel::Ephemeral {
                life: EphemeralLife::Stopping { token },
                ..
            }
            | BrowserModel::Persistent {
                life: PersistentLife::Stopping { token, .. },
                ..
            } => Some(*token),
            BrowserModel::Ephemeral { .. } | BrowserModel::Persistent { .. } => None,
        }
    }

    fn copying_op(model: &BrowserModel) -> Option<CopyOp> {
        match model {
            BrowserModel::Persistent {
                life: PersistentLife::Copying { op, .. },
                ..
            } => Some(*op),
            BrowserModel::Ephemeral { .. } | BrowserModel::Persistent { .. } => None,
        }
    }

    /// The invariants of "Coverage test" that hold for one step.
    #[allow(clippy::wildcard_enum_match_arm)]
    fn check_step(
        before: &BrowserModel,
        event: &Event,
        after: &Option<BrowserModel>,
        effects: &[Effect],
        seen: &mut std::collections::HashSet<Token>,
    ) {
        let what = format!("{before:?} + {event:?} -> {after:?} {effects:?}");
        for effect in effects {
            match effect {
                Effect::Spawn {
                    token,
                    port,
                    binary,
                } => {
                    let after = after.as_ref().expect(&what);
                    assert_eq!(is_starting(after), Some(*token), "{what}");
                    assert!(seen.insert(*token), "spawn token reused: {what}");
                    assert_eq!(port, &after.id().port, "{what}");
                    assert_eq!(binary, &after.id().binary, "{what}");
                }
                Effect::Stop { token } => {
                    let after = after.as_ref().expect(&what);
                    assert_eq!(is_stopping(after), Some(*token), "{what}");
                    assert_eq!(is_stopping(before), None, "{what}");
                }
                Effect::Copy(op) => {
                    let after = after.as_ref().expect(&what);
                    assert_eq!(copying_op(after), Some(*op), "{what}");
                    assert_eq!(copying_op(before), None, "{what}");
                    if !resets_without_baseline(before) {
                        assert!(
                            !(*op == CopyOp::ResetToBaseline
                                && baseline_of(after) == Some(Baseline::None)),
                            "{what}"
                        );
                    }
                }
                Effect::RemoveDir
                | Effect::WriteMeta
                | Effect::PublishEndpoint
                | Effect::UnpublishEndpoint
                | Effect::Notice(_) => {}
            }
        }
        assert!(!(before.wants_running() && before.doomed()), "{what}");
        if let Some(after) = after {
            assert!(!(after.wants_running() && after.doomed()), "{what}");
        }
        if before.doomed() {
            assert!(after.as_ref().is_none_or(BrowserModel::doomed), "{what}");
            assert!(
                !effects.iter().any(|e| matches!(e, Effect::Spawn { .. })),
                "{what}"
            );
        }
        match event {
            Event::Rename { .. } => {
                let after = after.as_ref().expect(&what);
                let mut renamed_back = after.clone();
                match &mut renamed_back {
                    BrowserModel::Ephemeral { id, .. } | BrowserModel::Persistent { id, .. } => {
                        id.name = before.id().name.clone()
                    }
                }
                assert_eq!(&renamed_back, before, "only the name changes: {what}");
                assert!(effects.iter().all(|e| *e == Effect::WriteMeta), "{what}");
            }
            Event::OriginRemoved { keep } => {
                if *keep {
                    let after = after.as_ref().expect(&what);
                    assert_eq!(state_index(after), state_index(before), "{what}");
                    assert!(
                        !effects.iter().any(|e| matches!(
                            e,
                            Effect::Stop { .. } | Effect::Spawn { .. } | Effect::RemoveDir
                        )),
                        "{what}"
                    );
                }
                // A doomed browser is gone but for its stop or copy.
                assert!(
                    after
                        .as_ref()
                        .is_none_or(|after| after.id().origin_group.is_none() || after.doomed()),
                    "{what}"
                );
            }
            _ => {}
        }
        // A browser's name changes only through its own Rename: no other
        // event (a group's rename sends none) touches it.
        if !matches!(event, Event::Rename { .. })
            && let Some(after) = after
        {
            assert_eq!(
                after.id().name,
                before.id().name,
                "only Rename renames: {what}"
            );
        }
        let removes = effects.iter().filter(|e| **e == Effect::RemoveDir).count();
        assert_eq!(removes, usize::from(after.is_none()), "{what}");
        if after.is_none() && is_persistent(before) {
            assert!(*event == Event::Delete || doomed_by_spec(before), "{what}");
        }
        if let Some(after) = after {
            if !resets_without_baseline(before) {
                assert!(!resets_without_baseline(after), "{what}");
            }
            match (is_persistent(before), is_persistent(after)) {
                (true, false) => panic!("persistent became ephemeral: {what}"),
                (false, true) => {
                    assert_eq!(*event, Event::SaveBaseline, "{what}");
                    assert!(is_stopping(after).is_some(), "{what}");
                    assert_eq!(before.id(), after.id(), "{what}");
                    assert_eq!(model_token(before), model_token(after), "{what}");
                    assert_eq!(effects.first(), Some(&Effect::WriteMeta), "{what}");
                }
                (false, false) | (true, true) => {}
            }
            let (from, to) = (baseline_of(before), baseline_of(after));
            if from.is_some() && from != to {
                assert_eq!(to, Some(Baseline::Saved), "{what}");
                assert_eq!(copying_op(before), Some(CopyOp::SaveBaseline), "{what}");
                assert_eq!(*event, Event::CopyDone { result: Ok(()) }, "{what}");
            }
        }
    }

    /// The spec's doomed set, written out for the coverage test.
    fn doomed_by_spec(model: &BrowserModel) -> bool {
        matches!(
            model,
            BrowserModel::Ephemeral {
                life: EphemeralLife::Stopping { .. },
                ..
            } | BrowserModel::Persistent {
                life: PersistentLife::Stopping {
                    then: AfterStop::Delete
                        | AfterStop::Copy {
                            then: AfterCopy::Delete,
                            ..
                        },
                    ..
                } | PersistentLife::Copying {
                    then: AfterCopy::Delete,
                    ..
                },
                ..
            }
        )
    }

    // --- phase 3: derived accessors ---------------------------------------

    /// Persistent life indices (`state_index` − 3 − 18 × baseline).
    const P_STOPPED: usize = 0;
    const P_RUNNING: [usize; 2] = [1, 2];
    /// `Stopping` with `Restart` or `Copy{_, Restart}`, `Copying` with `Restart`.
    const P_RESTARTING: [usize; 5] = [4, 6, 9, 12, 15];
    /// `Stopping(Delete)`, `Stopping(Copy{_, Delete})`, `Copying(_, Delete)`.
    const P_DOOMED: [usize; 5] = [5, 8, 11, 14, 17];

    /// Every state with its index, split into the ephemeral index or the
    /// persistent baseline and life index.
    /// `Ok(ephemeral index)` or `Err((baseline, persistent life index))`.
    type Split = Result<usize, (Baseline, usize)>;

    fn every_state() -> Vec<(BrowserModel, Split)> {
        samples(&pinned(), &mut TokenSource::new())
            .into_iter()
            .map(|model| {
                let index = state_index(&model);
                let split = if index < E_LIFE_COUNT {
                    Ok(index)
                } else {
                    let baseline = if index < E_LIFE_COUNT + P_LIFE_COUNT {
                        Baseline::None
                    } else {
                        Baseline::Saved
                    };
                    Err((baseline, (index - E_LIFE_COUNT) % P_LIFE_COUNT))
                };
                (model, split)
            })
            .collect()
    }

    // sdlint: proves BrowserRunner "a failed meta write is a toast and is retried, except for a browser that is gone or doomed"
    #[test]
    fn a_failed_meta_write_is_retried_only_for_a_browser_that_stays() {
        assert_eq!(meta_to_retry(None), None);
        for (model, _) in every_state() {
            let want = (!model.doomed()).then(|| model.meta());
            assert_eq!(meta_to_retry(Some(&model)), want, "{model:?}");
        }
    }

    #[test]
    fn endpoint_is_there_only_while_ready() {
        for (model, split) in every_state() {
            let ready = matches!(split, Ok(1) | Err((_, 2)));
            let want = ready.then(|| endpoint(9222));
            assert_eq!(model.endpoint(), want.as_ref(), "{model:?}");
        }
    }

    #[test]
    fn wants_running_for_every_state() {
        for (model, split) in every_state() {
            let want = match split {
                Ok(e) => e < 2,
                Err((_, life)) => P_RUNNING.contains(&life) || P_RESTARTING.contains(&life),
            };
            assert_eq!(model.wants_running(), want, "{model:?}");
        }
    }

    #[test]
    fn doomed_for_every_state() {
        for (model, split) in every_state() {
            let want = match split {
                Ok(e) => e == 2,
                Err((_, life)) => P_DOOMED.contains(&life),
            };
            assert_eq!(model.doomed(), want, "{model:?}");
            assert_eq!(model.doomed(), doomed_by_spec(&model), "{model:?}");
        }
    }

    // sdlint: proves no_automatic_deletion
    // sdlint: proves ShutdownPath "the exit stops every process with one shared deadline, also those a stop worker holds, and removes only the directories of ephemeral and doomed browsers, renamed to trash before any delete, each with the old directory it still owes its migration"
    #[test]
    fn quit_removes_every_ephemeral_and_every_doomed_browser() {
        for (model, split) in every_state() {
            let want = match split {
                Ok(_) => QuitAction::Remove,
                Err((_, life)) if P_DOOMED.contains(&life) => QuitAction::Remove,
                Err(_) => QuitAction::Keep,
            };
            assert_eq!(model.quit(), want, "{model:?}");
        }
    }

    #[test]
    fn menu_for_every_state() {
        let by_baseline = |baseline| match baseline {
            Baseline::None => SaveEntry::Save,
            Baseline::Saved => SaveEntry::Update,
        };
        for (model, split) in every_state() {
            let busy = |persistent: bool, doomed: bool, restarting: bool| Menu {
                save: SaveEntry::Unavailable,
                reset: false,
                delete: !doomed,
                close: restarting,
                lock: persistent,
                rename: !doomed,
            };
            let want = match split {
                Ok(2) => busy(false, true, false),
                Ok(_) => Menu {
                    save: SaveEntry::Save,
                    reset: false,
                    delete: true,
                    close: true,
                    lock: false,
                    rename: true,
                },
                Err((baseline, P_STOPPED)) => Menu {
                    save: by_baseline(baseline),
                    reset: baseline == Baseline::Saved,
                    delete: true,
                    close: false,
                    lock: true,
                    rename: true,
                },
                Err((baseline, life)) if P_RUNNING.contains(&life) => Menu {
                    save: by_baseline(baseline),
                    reset: baseline == Baseline::Saved,
                    delete: true,
                    close: true,
                    lock: true,
                    rename: true,
                },
                Err((_, life)) => {
                    busy(true, P_DOOMED.contains(&life), P_RESTARTING.contains(&life))
                }
            };
            assert_eq!(model.menu(), want, "{model:?}");
        }
    }

    #[test]
    fn run_state_for_every_state() {
        for (model, split) in every_state() {
            let want = match split {
                Ok(0) => RunState::Coming,
                Ok(1) => RunState::Ready(endpoint(9222)),
                Ok(_) => RunState::Going,
                Err((_, 2)) => RunState::Ready(endpoint(9222)),
                Err((_, life)) if life == 1 || P_RESTARTING.contains(&life) => RunState::Coming,
                Err((_, life)) if P_DOOMED.contains(&life) => RunState::Going,
                Err(_) => RunState::Stopped,
            };
            assert_eq!(model.run_state(), want, "{model:?}");
        }
    }

    #[test]
    fn rename_is_offered_for_every_state_but_the_doomed() {
        for (model, split) in every_state() {
            let doomed = match split {
                Ok(e) => e == 2,
                Err((_, life)) => P_DOOMED.contains(&life),
            };
            assert_eq!(model.menu().rename, !doomed, "{model:?}");
        }
    }

    // sdlint: proves BrowserMenus "Update baseline, Reset and Delete completely ask for a confirmation; a first Save baseline and Close do not, also for another group's home"
    #[test]
    fn confirm_for_each_action_and_save_entry() {
        for save in [SaveEntry::Save, SaveEntry::Update, SaveEntry::Unavailable] {
            for lock in [false, true] {
                let menu = Menu {
                    save,
                    reset: true,
                    delete: true,
                    close: true,
                    lock,
                    rename: true,
                };
                let asks = |action| {
                    let got = confirm(action, &menu);
                    if let Some(c) = &got {
                        assert!(c.destructive, "{action:?}");
                        assert!(!c.heading.is_empty() && !c.body.is_empty());
                        assert!(!c.confirm_label.is_empty());
                    }
                    got.is_some()
                };
                assert_eq!(asks(UserAction::SaveBaseline), save == SaveEntry::Update);
                assert!(asks(UserAction::ResetToBaseline));
                assert!(asks(UserAction::Delete));
            }
        }
    }

    #[test]
    fn confirm_of_delete_mentions_the_baseline_only_of_a_persistent_browser() {
        let menu = |lock| Menu {
            save: SaveEntry::Save,
            reset: false,
            delete: true,
            close: true,
            lock,
            rename: true,
        };
        let body = |lock| confirm(UserAction::Delete, &menu(lock)).unwrap().body;
        assert!(body(true).contains("baseline"));
        assert!(!body(false).contains("baseline"));
    }

    // sdlint: proves no_automatic_deletion
    // sdlint: proves HomeLinks "a group rename renames no browser"
    // sdlint: proves BrowserLifecycle "every pair of state and event is stepped by a test against transition tables encoded apart from the code"
    // sdlint: proves BrowserLifecycle "the directory is removed exactly when the model is gone, and of a persistent browser only on Delete completely or from a doomed state"
    // sdlint: proves BrowserLifecycle "a doomed browser only ends: no event leads out of the doomed set and none spawns it; wants_running and doomed are never both true"
    // sdlint: proves BrowserLifecycle "an event that carries a token other than the current incarnation's changes nothing and emits nothing"
    // sdlint: proves BrowserLifecycle "a copy runs only after a clean stop, never on an ephemeral browser, and never a reset without a saved baseline; the baseline changes only to saved, only by a successful save"
    #[test]
    fn step_follows_the_transition_tables_for_every_state_and_event() {
        let identities = [
            Identity {
                binary: None,
                port: None,
                ..identity()
            },
            Identity {
                port: Some(9222),
                ..identity()
            },
        ];
        let mut tokens = TokenSource::new();
        let mut seen = std::collections::HashSet::new();
        let sampled: Vec<BrowserModel> = samples(&pinned(), &mut TokenSource::new())
            .iter()
            .map(shape)
            .collect();
        let has_sample = |model: &BrowserModel| sampled.contains(&shape(model));
        let (created, _) = BrowserModel::create(identity(), &mut TokenSource::new());
        assert!(has_sample(&created), "no sample for {created:?}");
        for persistence in [
            None,
            Some(PersistenceMeta::Persistent {
                baseline: Baseline::None,
            }),
            Some(PersistenceMeta::Persistent {
                baseline: Baseline::Saved,
            }),
        ] {
            let Load::Model { model, .. } = BrowserModel::load(BrowserMeta {
                persistence,
                ..meta("u1", "n", None, None)
            }) else {
                panic!("no model");
            };
            assert!(has_sample(&model), "no sample for {model:?}");
        }
        for id in &identities {
            let states = samples(id, &mut tokens);
            let mut ops: Vec<usize> = OPS.into_iter().map(op_index).collect();
            ops.sort_unstable();
            assert_eq!(ops, (0..OP_COUNT).collect::<Vec<_>>());
            let mut thens: Vec<usize> = AFTER_COPY.iter().map(after_copy_index).collect();
            thens.sort_unstable();
            assert_eq!(thens, (0..AFTER_COPY_COUNT).collect::<Vec<_>>());
            let mut stops: Vec<usize> = every_after_stop().iter().map(after_stop_index).collect();
            stops.sort_unstable();
            assert_eq!(stops, (0..AFTER_STOP_COUNT).collect::<Vec<_>>());
            let mut indices: Vec<usize> = states.iter().map(state_index).collect();
            indices.sort_unstable();
            assert_eq!(indices, (0..STATES).collect::<Vec<_>>());
            let mut covered: Vec<usize> = events(tokens.next()).iter().map(event_index).collect();
            covered.dedup();
            assert_eq!(covered, (0..EVENTS).collect::<Vec<_>>());
            for state in &states {
                seen.extend(model_token(state));
                let current = model_token(state).unwrap_or_else(|| tokens.next());
                let stale = tokens.next();
                let stale_events = events(stale)
                    .into_iter()
                    .filter(|e| event_token(e).is_some());
                for event in events(current).into_iter().chain(stale_events) {
                    let fresh = Token(tokens.next);
                    let want = expected(state, &event, fresh);
                    let got = state.clone().step(event.clone(), &mut tokens);
                    assert_eq!(got, want, "{state:?} + {event:?}");
                    if let Some(next) = &got.0 {
                        assert!(has_sample(next), "no sample for {next:?}");
                    }
                    check_step(state, &event, &got.0, &got.1, &mut seen);
                    if event_token(&event) == Some(stale) {
                        assert_eq!(got, (Some(state.clone()), vec![]), "stale {event:?}");
                    }
                }
            }
        }
    }

    // --- phase 3: copies -----------------------------------------------------

    /// Every path below `dir`, relative, sorted, without following symlinks:
    /// directories end in `/`, symlinks in `@`.
    fn tree(dir: &Path) -> Vec<String> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let kind = entry.file_type().unwrap();
                if kind.is_symlink() {
                    out.push(format!("{rel}@"));
                } else if kind.is_dir() {
                    out.push(format!("{rel}/"));
                    walk(base, &path, out);
                } else {
                    out.push(rel);
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    fn write_file(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[cfg(unix)]
    #[test]
    fn sync_tree_walks_a_copied_tree_without_following_links() {
        let dir = temp_dir("sync-tree");
        write_file(&dir.join("t/Default/Cookies"), "c");
        write_file(&dir.join("t/Local State"), "{}");
        std::os::unix::fs::symlink("/nonexistent/x", dir.join("t/SingletonCookie")).unwrap();
        assert!(sync_tree(&dir.join("t")).is_ok());
        assert!(sync_tree(&dir.join("missing")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    // sdlint: proves BrowserDirectory "the copy follows no symlink, skips Chromium's lock files and regenerable caches, keeps file modes and creates directories 0700"
    #[cfg(unix)]
    #[test]
    fn copy_profile_skips_locks_and_caches_keeps_modes_and_never_follows_links() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = temp_dir("copy-profile");
        let from = dir.join("from");
        write_file(&from.join("Local State"), "{}");
        write_file(&from.join("Default/Cookies"), "c");
        write_file(&from.join("Default/Cache/Cache_Data/x"), "cache");
        write_file(&from.join("Default/Code Cache/js/x"), "cache");
        write_file(&from.join("GPUCache/x"), "cache");
        write_file(&from.join("ShaderCache/x"), "cache");
        let script = from.join("Default/Extensions/e/run.sh");
        write_file(&script, "#!/bin/sh");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o751)).unwrap();
        write_file(
            &from.join("DevToolsActivePort"),
            "9222\n/devtools/browser/x",
        );
        symlink("host-42", from.join("SingletonLock")).unwrap();
        symlink("/nonexistent/cookie", from.join("SingletonCookie")).unwrap();
        symlink("/nonexistent/socket", from.join("SingletonSocket")).unwrap();
        let elsewhere = dir.join("elsewhere");
        write_file(&elsewhere.join("secret"), "s");
        symlink(&elsewhere, from.join("Default/linked")).unwrap();

        let to = dir.join("to");
        copy_profile(&from, &to).unwrap();

        assert_eq!(
            tree(&to),
            vec![
                "Default/",
                "Default/Cookies",
                "Default/Extensions/",
                "Default/Extensions/e/",
                "Default/Extensions/e/run.sh",
                "Default/linked@",
                "Local State",
            ]
        );
        assert_eq!(fs::read_link(to.join("Default/linked")).unwrap(), elsewhere);
        assert_eq!(fs::read_to_string(to.join("Default/Cookies")).unwrap(), "c");
        assert_eq!(mode(&to.join("Default/Extensions/e/run.sh")), 0o751);
        for d in ["", "Default", "Default/Extensions", "Default/Extensions/e"] {
            assert_eq!(mode(&to.join(d)), 0o700, "{d:?}");
        }
    }

    #[test]
    fn cache_dirs_are_the_regenerable_chromium_caches() {
        assert_eq!(
            CACHE_DIRS,
            [
                "Cache",
                "Code Cache",
                "GPUCache",
                "GrShaderCache",
                "GraphiteDawnCache",
                "ShaderCache",
                "DawnGraphiteCache",
                "DawnWebGPUCache",
                "component_crx_cache",
                "extensions_crx_cache",
            ]
        );
    }

    #[test]
    fn copy_profile_under_a_file_fails() {
        let dir = temp_dir("copy-under-file");
        write_file(&dir.join("from/f"), "x");
        write_file(&dir.join("blocker"), "not a directory");
        assert!(copy_profile(&dir.join("from"), &dir.join("blocker/to")).is_err());
    }

    /// A browser directory with `profile/` holding `profile` and, if given,
    /// `baseline/` holding `baseline` (each as a file `f`).
    fn browser_with(name: &str, profile: &str, baseline: Option<&str>) -> TempDir {
        let dir = temp_dir(name);
        write_file(&dir.join("profile/f"), profile);
        if let Some(b) = baseline {
            write_file(&dir.join("baseline/f"), b);
        }
        dir
    }

    fn read(dir: &Path, rel: &str) -> String {
        fs::read_to_string(dir.join(rel)).unwrap()
    }

    #[test]
    fn first_save_copies_the_profile_to_a_new_baseline() {
        let dir = browser_with("swap-first-save", "p", None);
        swap_copy(&dir, CopyOp::SaveBaseline).unwrap();
        assert_eq!(names_in(&dir), vec!["baseline", "profile"]);
        assert_eq!(read(&dir, "baseline/f"), "p");
        assert_eq!(read(&dir, "profile/f"), "p");
    }

    // sdlint: proves BrowserDirectory "save and reset copy into a .tmp, sync it, rename the old target to .old, put the copy in place and only then delete .old; on failure the previous target is untouched"
    #[test]
    fn update_replaces_the_baseline() {
        let dir = browser_with("swap-update", "p", Some("b"));
        write_file(&dir.join("baseline/stale"), "s");
        swap_copy(&dir, CopyOp::SaveBaseline).unwrap();
        assert_eq!(names_in(&dir), vec!["baseline", "profile"]);
        assert_eq!(tree(&dir.join("baseline")), vec!["f"]);
        assert_eq!(read(&dir, "baseline/f"), "p");
    }

    // sdlint: proves BrowserDirectory "save and reset copy into a .tmp, sync it, rename the old target to .old, put the copy in place and only then delete .old; on failure the previous target is untouched"
    #[test]
    fn reset_replaces_the_profile() {
        let dir = browser_with("swap-reset", "p", Some("b"));
        write_file(&dir.join("profile/History"), "h");
        swap_copy(&dir, CopyOp::ResetToBaseline).unwrap();
        assert_eq!(names_in(&dir), vec!["baseline", "profile"]);
        assert_eq!(tree(&dir.join("profile")), vec!["f"]);
        assert_eq!(read(&dir, "profile/f"), "b");
        assert_eq!(read(&dir, "baseline/f"), "b");
    }

    #[test]
    fn a_stale_old_target_does_not_block_the_swap() {
        let dir = browser_with("swap-stale-old", "p", Some("b"));
        write_file(&dir.join("baseline.old/f"), "older");
        swap_copy(&dir, CopyOp::SaveBaseline).unwrap();
        assert_eq!(names_in(&dir), vec!["baseline", "profile"]);
        assert_eq!(read(&dir, "baseline/f"), "p");
    }

    #[test]
    fn a_source_that_is_no_directory_fails_before_any_tmp_and_keeps_the_target() {
        // A regular file where the source directory should be fails for
        // root too (permission bits would not).
        let dir = temp_dir("swap-fail-source");
        write_file(&dir.join("profile"), "not a directory");
        write_file(&dir.join("baseline/f"), "b");
        assert!(swap_copy(&dir, CopyOp::SaveBaseline).is_err());
        assert_eq!(names_in(&dir), vec!["baseline", "profile"]);
        assert_eq!(read(&dir, "baseline/f"), "b");
    }

    #[test]
    fn an_old_target_without_its_target_is_renamed_back_before_a_save() {
        let dir = temp_dir("swap-old-without-target-save");
        write_file(&dir.join("profile/f"), "p");
        write_file(&dir.join("baseline.old/f"), "older");
        swap_copy(&dir, CopyOp::SaveBaseline).unwrap();
        assert_eq!(names_in(&dir), vec!["baseline", "profile"]);
        assert_eq!(read(&dir, "baseline/f"), "p");
    }

    #[test]
    fn an_old_profile_without_a_profile_is_renamed_back_even_if_the_reset_fails() {
        // A regular file where `baseline/` should be: the copy fails, for
        // root too. The set-aside profile must be back in place.
        let dir = temp_dir("swap-old-without-target-reset");
        write_file(&dir.join("profile.old/f"), "the only real copy");
        write_file(&dir.join("baseline"), "not a directory");
        assert!(swap_copy(&dir, CopyOp::ResetToBaseline).is_err());
        assert_eq!(names_in(&dir), vec!["baseline", "profile"]);
        assert_eq!(read(&dir, "profile/f"), "the only real copy");
    }

    #[test]
    fn a_failing_rename_back_of_the_old_target_stops_the_copy_and_deletes_nothing() {
        let dir = temp_dir("swap-old-rename-back-fails");
        write_file(&dir.join("baseline/f"), "b");
        write_file(&dir.join("profile.old/f"), "the only real copy");
        write_file(&dir.join("profile.tmp/half"), "h");
        let err = swap_copy_by(&dir, CopyOp::ResetToBaseline, |_, _| {
            Err(io::Error::other("EXDEV"))
        })
        .unwrap_err();
        assert!(err.0.contains("profile.old"), "{err:?}");
        assert_eq!(
            names_in(&dir),
            vec!["baseline", "profile.old", "profile.tmp"]
        );
        assert_eq!(read(&dir, "profile.old/f"), "the only real copy");
    }

    // sdlint: proves BrowserDirectory "save and reset copy into a .tmp, sync it, rename the old target to .old, put the copy in place and only then delete .old; on failure the previous target is untouched"
    #[test]
    fn a_failing_swap_rename_puts_the_old_target_back() {
        let dir = browser_with("swap-rollback", "p", Some("b"));
        let err = swap_copy_by(&dir, CopyOp::SaveBaseline, |from, to| {
            if from.ends_with("baseline.tmp") {
                Err(io::Error::other("EIO"))
            } else {
                fs::rename(from, to)
            }
        })
        .unwrap_err();
        assert!(err.0.contains("EIO"), "{err:?}");
        assert_eq!(names_in(&dir), vec!["baseline", "profile"]);
        assert_eq!(read(&dir, "baseline/f"), "b");
    }

    #[test]
    fn a_failing_rollback_says_where_the_old_target_is_and_removes_nothing() {
        let dir = browser_with("swap-rollback-fails", "p", Some("b"));
        let err = swap_copy_by(&dir, CopyOp::SaveBaseline, |from, to| {
            if from.ends_with("baseline") {
                fs::rename(from, to)
            } else {
                Err(io::Error::other("EIO"))
            }
        })
        .unwrap_err();
        assert!(err.0.contains("baseline.old"), "{err:?}");
        assert!(err.0.contains("missing"), "{err:?}");
        assert_eq!(
            names_in(&dir),
            vec!["baseline.old", "baseline.tmp", "profile"]
        );
        assert_eq!(read(&dir, "baseline.old/f"), "b");
    }

    // sdlint: proves ShutdownPath "a copy running at exit is abandoned; its browser is persistent by then and kept, and either the old or the new version of its target is intact"
    /// A copy abandoned at exit (its worker thread dies with the process)
    /// stops between two of its steps. Whichever rename it stops before,
    /// the target holds the old or the new version, or is missing while
    /// `<target>.old` holds the old one, which the next start puts back.
    #[test]
    fn a_copy_abandoned_between_its_steps_leaves_the_old_or_the_new_version() {
        for (op, target, old, new) in [
            (CopyOp::SaveBaseline, "baseline", "b", "p"),
            (CopyOp::ResetToBaseline, "profile", "p", "b"),
        ] {
            for stop_before in 0..3 {
                let dir = browser_with(
                    &format!("swap-abandoned-{target}-{stop_before}"),
                    "p",
                    Some("b"),
                );
                let renames = std::cell::Cell::new(0);
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    swap_copy_by(&dir, op, |from, to| {
                        if renames.get() == stop_before {
                            panic!("abandoned before rename {stop_before}");
                        }
                        renames.set(renames.get() + 1);
                        fs::rename(from, to)
                    })
                }));
                let what = format!(
                    "{op:?} stopped before rename {stop_before}: {:?}",
                    names_in(&dir)
                );
                let version = |rel: &str| fs::read_to_string(dir.join(rel).join("f")).ok();
                match version(target) {
                    Some(v) => assert!(v == old || v == new, "{what}"),
                    None => assert_eq!(
                        version(&format!("{target}.old")).as_deref(),
                        Some(old),
                        "{what}"
                    ),
                }
                if run.is_ok() {
                    assert_eq!(version(target).as_deref(), Some(new), "{what}");
                }
            }
        }
    }

    #[test]
    fn a_stale_tmp_is_replaced_not_fatal() {
        let dir = browser_with("swap-stale-tmp", "p", Some("b"));
        write_file(&dir.join("baseline.tmp/half"), "h");
        swap_copy(&dir, CopyOp::SaveBaseline).unwrap();
        assert_eq!(names_in(&dir), vec!["baseline", "profile"]);
        assert_eq!(tree(&dir.join("baseline")), vec!["f"]);
    }

    /// Longest path the kernel accepts (`PATH_MAX` less the NUL).
    const PATH_MAX: usize = 4095;

    #[test]
    fn a_copy_failing_halfway_removes_its_partial_tmp() {
        // A source file whose path fits PATH_MAX while its copy under the
        // longer `baseline.tmp` does not: ENAMETOOLONG, for root too, after
        // the copy has made `baseline.tmp` and the directories above it.
        let dir = browser_with("swap-fail-halfway", "p", Some("b"));
        let target = PATH_MAX - 2;
        let mut deep = dir.join("profile");
        let room = |deep: &Path| target - deep.as_os_str().len() - 1;
        while room(&deep) > 255 {
            deep = deep.join("d".repeat(200.min(room(&deep) - 2)));
        }
        let file = deep.join("f".repeat(room(&deep)));
        write_file(&file, "x");
        let file_len = file.as_os_str().len();
        assert_eq!(file_len, target);
        assert!(file_len + "baseline.tmp".len() - "profile".len() > PATH_MAX);

        // The precondition: this copy fails with a partial `.tmp` on disk.
        let probe = dir.join("baseline.tmp");
        assert!(copy_profile(&dir.join("profile"), &probe).is_err());
        assert!(!names_in(&probe).is_empty(), "failed before any content");
        fs::remove_dir_all(&probe).unwrap();

        assert!(swap_copy(&dir, CopyOp::SaveBaseline).is_err());
        assert_eq!(names_in(&dir), vec!["baseline", "profile"]);
        assert_eq!(read(&dir, "baseline/f"), "b");
        fs::remove_dir_all(&dir).unwrap();
    }

    // --- phase 3: what the app shows and loads ------------------------------

    #[test]
    fn each_user_action_is_its_event() {
        assert_eq!(action_event(UserAction::SaveBaseline), Event::SaveBaseline);
        assert_eq!(
            action_event(UserAction::ResetToBaseline),
            Event::ResetToBaseline
        );
        assert_eq!(action_event(UserAction::Delete), Event::Delete);
    }

    fn menu(save: SaveEntry, reset: bool, delete: bool, close: bool) -> Menu {
        Menu {
            save,
            reset,
            delete,
            close,
            lock: true,
            rename: true,
        }
    }

    #[test]
    fn save_and_update_are_two_entries_of_which_at_most_one_is_enabled() {
        let save = menu(SaveEntry::Save, false, false, false);
        assert!(MenuEntry::SaveBaseline.enabled(&save));
        assert!(!MenuEntry::UpdateBaseline.enabled(&save));
        let update = menu(SaveEntry::Update, false, false, false);
        assert!(!MenuEntry::SaveBaseline.enabled(&update));
        assert!(MenuEntry::UpdateBaseline.enabled(&update));
        let busy = menu(SaveEntry::Unavailable, false, false, false);
        assert!(!MenuEntry::SaveBaseline.enabled(&busy));
        assert!(!MenuEntry::UpdateBaseline.enabled(&busy));
    }

    #[test]
    fn reset_delete_and_close_follow_the_menu() {
        let none = menu(SaveEntry::Unavailable, false, false, false);
        let all = menu(SaveEntry::Unavailable, true, true, true);
        for entry in [MenuEntry::Reset, MenuEntry::Delete, MenuEntry::Close] {
            assert!(!entry.enabled(&none), "{entry:?}");
            assert!(entry.enabled(&all), "{entry:?}");
        }
        let only_reset = menu(SaveEntry::Unavailable, true, false, false);
        assert!(MenuEntry::Reset.enabled(&only_reset));
        assert!(!MenuEntry::Delete.enabled(&only_reset));
        assert!(!MenuEntry::Close.enabled(&only_reset));
    }

    #[test]
    fn rename_has_no_action_and_follows_the_menu() {
        let mut offered = menu(SaveEntry::Unavailable, false, false, false);
        assert!(MenuEntry::Rename.enabled(&offered));
        offered.rename = false;
        assert!(!MenuEntry::Rename.enabled(&offered));
        assert_eq!(MenuEntry::Rename.action(), None);
        assert_eq!(MenuEntry::Rename.label(), "Rename…");
        assert_eq!(MenuEntry::ALL[0], MenuEntry::Rename);
    }

    #[test]
    fn every_entry_but_close_is_a_user_action_with_a_label_and_a_name() {
        assert_eq!(
            MenuEntry::SaveBaseline.action(),
            Some(UserAction::SaveBaseline)
        );
        assert_eq!(
            MenuEntry::UpdateBaseline.action(),
            Some(UserAction::SaveBaseline)
        );
        assert_eq!(MenuEntry::Reset.action(), Some(UserAction::ResetToBaseline));
        assert_eq!(MenuEntry::Delete.action(), Some(UserAction::Delete));
        assert_eq!(MenuEntry::Close.action(), None);
        assert_eq!(MenuEntry::SaveBaseline.label(), "Save baseline");
        assert_eq!(MenuEntry::UpdateBaseline.label(), "Update baseline…");
        assert_eq!(MenuEntry::Reset.label(), "Reset to baseline…");
        assert_eq!(MenuEntry::Delete.label(), "Delete completely…");
        assert_eq!(MenuEntry::Close.label(), "Close browser");
        let names: std::collections::HashSet<&str> =
            MenuEntry::ALL.iter().map(|e| e.name()).collect();
        assert_eq!(names.len(), MenuEntry::ALL.len());
    }

    #[test]
    fn a_failed_start_is_a_start_dialog_with_the_error() {
        assert_eq!(
            notice_show(&Notice::SpawnFailed(
                "Chromium could not be started.".into()
            )),
            (
                NoticeChannel::StartDialog,
                "Chromium could not be started.".to_string()
            )
        );
    }

    #[test]
    fn a_cdp_timeout_is_a_toast() {
        let (channel, text) = notice_show(&Notice::CdpTimeout);
        assert_eq!(channel, NoticeChannel::Toast);
        assert!(text.contains("10 seconds"), "{text}");
    }

    #[test]
    fn a_failed_copy_is_a_dialog_naming_the_operation_and_the_error() {
        let (channel, text) = notice_show(&Notice::CopyFailed {
            op: CopyOp::SaveBaseline,
            error: "disk full".into(),
        });
        assert_eq!(channel, NoticeChannel::Dialog);
        assert!(text.contains("baseline could not be saved"), "{text}");
        assert!(text.contains("disk full"), "{text}");
        let (channel, text) = notice_show(&Notice::CopyFailed {
            op: CopyOp::ResetToBaseline,
            error: "disk full".into(),
        });
        assert_eq!(channel, NoticeChannel::Dialog);
        assert!(text.contains("could not be reset"), "{text}");
        assert!(text.contains("disk full"), "{text}");
    }

    #[test]
    fn a_changed_binary_is_a_dialog_saying_which_logins_are_missing() {
        let (channel, text) = notice_show(&Notice::BinaryChanged {
            from: "google-chrome".into(),
            to: "chromium".into(),
        });
        assert_eq!(channel, NoticeChannel::Dialog);
        assert!(
            text.contains("Logins saved with google-chrome will be missing"),
            "{text}"
        );
        assert!(text.contains("chromium"), "{text}");
    }

    fn persistent_meta(uuid: &str, persistence: Option<PersistenceMeta>) -> BrowserMeta {
        BrowserMeta {
            persistence,
            ..meta(uuid, "n", Some("g1"), None)
        }
    }

    #[test]
    fn startup_loads_every_browser_with_a_model_and_reports_the_unknown_and_unreadable() {
        let scan = Scan {
            browsers: vec![
                entry(
                    ".trash-x",
                    MetaRead::Ok(persistent_meta(".trash-x", None)),
                    &["profile"],
                ),
                entry(
                    "eph",
                    MetaRead::Ok(persistent_meta("eph", Some(PersistenceMeta::Ephemeral))),
                    &["meta.json"],
                ),
                entry("gone", MetaRead::Missing, &[]),
                entry(
                    "old",
                    MetaRead::Ok(persistent_meta("old", None)),
                    &["meta.json"],
                ),
                entry(
                    "other",
                    MetaRead::Ok(persistent_meta("not-other", None)),
                    &["meta.json"],
                ),
                entry(
                    "saved",
                    MetaRead::Ok(persistent_meta(
                        "saved",
                        Some(PersistenceMeta::Persistent {
                            baseline: Baseline::Saved,
                        }),
                    )),
                    &["meta.json"],
                ),
                entry("torn", MetaRead::Unreadable("EOF".into()), &["meta.json"]),
                entry(
                    "later",
                    MetaRead::Ok(persistent_meta("later", Some(PersistenceMeta::Unknown))),
                    &["meta.json"],
                ),
            ],
            old: Vec::new(),
        };
        let found = startup_models(&scan);
        let loaded: Vec<(&str, bool)> = found
            .models
            .iter()
            .map(|(model, rewrite)| (model.id().uuid.as_str(), *rewrite))
            .collect();
        assert_eq!(loaded, vec![("old", true), ("saved", false)]);
        assert_eq!(
            found.models[1].0,
            BrowserModel::Persistent {
                id: Identity {
                    uuid: "saved".into(),
                    name: "n".into(),
                    origin_group: Some("g1".into()),
                    migrated_from: None,
                    binary: None,
                    port: None,
                },
                baseline: Baseline::Saved,
                life: PersistentLife::Stopped,
            }
        );
        assert_eq!(found.problems.len(), 3, "{:?}", found.problems);
        assert!(found.problems[0].contains("other"), "{:?}", found.problems);
        assert!(found.problems[1].contains("torn"), "{:?}", found.problems);
        assert!(found.problems[1].contains("EOF"), "{:?}", found.problems);
        assert!(found.problems[2].contains("later"), "{:?}", found.problems);
    }

    // --- fix round 1: findings 9-12 ----------------------------------------

    // sdlint: proves BrowserRunner "an ephemeral browser turning persistent has its meta on disk before the new model is installed, or the step is undone and the user told"
    #[test]
    fn turning_ephemeral_into_persistent_needs_its_meta_on_disk_first() {
        let ephemeral = persistent_meta("u1", Some(PersistenceMeta::Ephemeral));
        let none = persistent_meta(
            "u1",
            Some(PersistenceMeta::Persistent {
                baseline: Baseline::None,
            }),
        );
        let saved = persistent_meta(
            "u1",
            Some(PersistenceMeta::Persistent {
                baseline: Baseline::Saved,
            }),
        );
        assert!(meta_first(&ephemeral, &none));
        assert!(meta_first(&ephemeral, &saved));
        // Nothing to commit: no ephemeral one becomes persistent.
        assert!(!meta_first(&ephemeral, &ephemeral));
        assert!(!meta_first(&none, &saved));
        assert!(!meta_first(&saved, &none));
        assert!(!meta_first(&none, &none));
        assert!(!meta_first(&persistent_meta("u1", None), &none));
    }

    #[test]
    fn a_new_browser_whose_meta_cannot_be_written_fails_its_start_without_spawning() {
        let mut tokens = TokenSource { next: 7 };
        let (model, effects) = BrowserModel::create(identity(), &mut tokens);
        let got = commit(None, model.clone(), effects, |_| Err("disk full".into()));
        let Commit::Go {
            model: installed,
            effects,
            then: Some(then),
        } = got
        else {
            panic!("{got:?}");
        };
        assert_eq!(installed, model);
        assert_eq!(
            effects,
            Vec::new(),
            "nothing may run, least of all the spawn"
        );
        let Event::SpawnFailed { token, error } = &then else {
            panic!("{then:?}");
        };
        assert_eq!(Some(*token), model.token());
        assert!(error.contains("disk full"), "{error}");
        // The model's own answer: gone, its directory removed, the user told.
        let (next, effects) = installed.step(then, &mut tokens);
        assert_eq!(next, None);
        assert_eq!(effects[0], Effect::RemoveDir);
        assert!(matches!(effects[1], Effect::Notice(Notice::SpawnFailed(_))));
    }

    #[test]
    fn a_new_browser_whose_meta_is_written_starts() {
        let mut tokens = TokenSource { next: 7 };
        let (model, effects) = BrowserModel::create(identity(), &mut tokens);
        let mut written = None;
        let got = commit(None, model.clone(), effects.clone(), |meta| {
            written = Some(meta.clone());
            Ok(())
        });
        assert_eq!(written, Some(model.meta()));
        assert_eq!(
            got,
            Commit::Go {
                model,
                effects,
                then: None
            }
        );
    }

    // sdlint: proves BrowserRunner "an ephemeral browser turning persistent has its meta on disk before the new model is installed, or the step is undone and the user told"
    #[test]
    fn a_browser_turning_persistent_is_put_back_when_its_meta_cannot_be_written() {
        let before = e_model(identity(), e_ready());
        let (next, effects) = run(before.clone(), Event::SaveBaseline);
        let next = next.unwrap();
        let got = commit(Some(before.clone()), next, effects, |_| Err("EROFS".into()));
        assert_eq!(
            got,
            Commit::Refused {
                model: before,
                error: "EROFS".into()
            }
        );
    }

    #[test]
    fn a_browser_turning_persistent_goes_on_once_its_meta_is_written() {
        let before = e_model(identity(), e_ready());
        let (next, effects) = run(before.clone(), Event::SaveBaseline);
        let next = next.unwrap();
        let mut written = None;
        let got = commit(Some(before), next.clone(), effects.clone(), |meta| {
            written = Some(meta.clone());
            Ok(())
        });
        assert_eq!(written, Some(next.meta()));
        assert_eq!(
            got,
            Commit::Go {
                model: next,
                effects,
                then: None
            }
        );
    }

    #[test]
    fn a_step_that_needs_no_meta_first_writes_nothing_first() {
        let before = p_model(identity(), Baseline::Saved, ready());
        let (next, effects) = run(before.clone(), Event::Close);
        let next = next.unwrap();
        let got = commit(Some(before), next.clone(), effects.clone(), |_| {
            panic!("no write expected")
        });
        assert_eq!(
            got,
            Commit::Go {
                model: next,
                effects,
                then: None
            }
        );
    }

    #[test]
    fn a_browser_directory_with_content_but_no_meta_is_reported_at_start_up() {
        let scan = Scan {
            browsers: vec![
                entry("bare", MetaRead::Missing, &["profile"]),
                entry("empty", MetaRead::Missing, &[]),
                entry("temp", MetaRead::Missing, &[".meta.json.tmp"]),
                entry(".trash-x", MetaRead::Missing, &["profile"]),
            ],
            old: Vec::new(),
        };
        let found = startup_models(&scan);
        assert_eq!(found.problems.len(), 1, "{:?}", found.problems);
        assert!(found.problems[0].contains("bare"), "{:?}", found.problems);
        assert!(
            found.problems[0].contains("meta.json"),
            "{:?}",
            found.problems
        );
    }

    // sdlint: proves BrowserMenus "Save, Reset and Delete, New browser and Start are held until start-up maintenance is done; Rename is not"
    #[test]
    fn save_reset_and_delete_wait_for_start_up_maintenance() {
        let full = Menu {
            save: SaveEntry::Update,
            reset: true,
            delete: true,
            close: true,
            lock: true,
            rename: true,
        };
        assert_eq!(full.gated(true), full);
        let gated = full.gated(false);
        for entry in [
            MenuEntry::SaveBaseline,
            MenuEntry::UpdateBaseline,
            MenuEntry::Reset,
            MenuEntry::Delete,
        ] {
            assert!(!entry.enabled(&gated), "{entry:?}");
        }
        // Close and the lock do not wait.
        assert!(MenuEntry::Close.enabled(&gated));
        assert!(gated.lock);
        for action in [
            UserAction::SaveBaseline,
            UserAction::ResetToBaseline,
            UserAction::Delete,
        ] {
            assert!(!action_allowed(action, false), "{action:?}");
            assert!(action_allowed(action, true), "{action:?}");
        }
    }

    #[test]
    fn a_link_to_an_ephemeral_browser_does_not_block_the_migrations_link() {
        let groups = [group("g1", "work", Some("e1"))];
        let scan = Scan {
            browsers: vec![entry(
                "e1",
                MetaRead::Ok(persistent_meta("e1", Some(PersistenceMeta::Ephemeral))),
                &["meta.json", "profile"],
            )],
            old: vec!["g1".into()],
        };
        let refs = effective_links(&groups, &scan);
        assert_eq!(refs, vec![group("g1", "work", None)]);
        assert_eq!(
            migrate(&refs, &scan),
            vec![
                MigrationStep::CreateMeta(meta("n1", "work", Some("g1"), Some("g1"))),
                link("g1", "n1"),
                rename("g1", "n1"),
            ]
        );
    }

    #[test]
    fn links_to_browsers_without_a_model_are_absent_for_the_migration() {
        let groups = [
            group("g1", "a", Some("missing")),
            group("g2", "b", Some("torn")),
            group("g3", "c", Some("later")),
            group("g4", "d", Some("other")),
        ];
        let scan = Scan {
            browsers: vec![
                entry("torn", MetaRead::Unreadable("EOF".into()), &["meta.json"]),
                entry(
                    "later",
                    MetaRead::Ok(persistent_meta("later", Some(PersistenceMeta::Unknown))),
                    &["meta.json"],
                ),
                entry(
                    "other",
                    MetaRead::Ok(persistent_meta("someone-else", None)),
                    &["meta.json", "profile"],
                ),
            ],
            old: vec![],
        };
        assert_eq!(
            effective_links(&groups, &scan),
            vec![
                group("g1", "a", None),
                group("g2", "b", None),
                group("g3", "c", None),
                group("g4", "d", None),
            ]
        );
    }

    #[test]
    fn links_to_healthy_browsers_are_kept_for_the_migration() {
        let groups = [
            group("g1", "a", Some("p1")),
            group("g2", "b", Some("r1")),
            group("g3", "c", None),
        ];
        let scan = Scan {
            browsers: vec![
                entry(
                    "p1",
                    MetaRead::Ok(persistent_meta(
                        "p1",
                        Some(PersistenceMeta::Persistent {
                            baseline: Baseline::Saved,
                        }),
                    )),
                    &["baseline", "meta.json", "profile"],
                ),
                // A crashed migration's replay target: phase-2 meta, no
                // `profile/` yet.
                entry(
                    "r1",
                    MetaRead::Ok(meta("r1", "b", Some("g2"), Some("g2"))),
                    &["meta.json"],
                ),
            ],
            old: vec!["g2".into()],
        };
        let refs = effective_links(&groups, &scan);
        assert_eq!(refs, groups.to_vec());
        assert_eq!(migrate(&refs, &scan), vec![rename("g2", "r1")]);
    }

    #[test]
    fn sweep_plans_nothing_for_a_directory_whose_meta_names_another_uuid() {
        let scan = Scan {
            browsers: vec![
                entry(
                    "d1",
                    MetaRead::Ok(persistent_meta("e1", Some(PersistenceMeta::Ephemeral))),
                    &["meta.json", "profile"],
                ),
                entry(
                    "d2",
                    MetaRead::Ok(persistent_meta("p2", None)),
                    &["meta.json", "profile", "profile.tmp"],
                ),
            ],
            old: vec![],
        };
        assert_eq!(plan_sweep(&scan), vec![old_root_rmdir()]);
    }

    // --- phase 4: naming, home choice, start menu --------------------------

    // sdlint: proves BrowserMenus "a new or changed name is trimmed, non-empty, free of control characters, does not start with -, is not list, and is unique exactly and case-sensitively; legacy names are shown as they are"
    #[test]
    fn check_name_accepts_a_valid_name_trimmed() {
        assert_eq!(check_name("  web  ", &[]), Ok("web".to_string()));
        assert_eq!(check_name("my web 2", &["web"]), Ok("my web 2".into()));
    }

    #[test]
    fn check_name_rejects_an_empty_or_blank_name() {
        assert_eq!(check_name("", &[]), Err(NameError::Empty));
        assert_eq!(check_name(" \t ", &[]), Err(NameError::Empty));
    }

    // sdlint: proves BrowserMenus "a new or changed name is trimmed, non-empty, free of control characters, does not start with -, is not list, and is unique exactly and case-sensitively; legacy names are shown as they are"
    #[test]
    fn check_name_rejects_control_characters() {
        assert_eq!(check_name("a\tb", &[]), Err(NameError::ControlChar));
        assert_eq!(check_name("a\nb", &[]), Err(NameError::ControlChar));
    }

    // sdlint: proves BrowserMenus "a new or changed name is trimmed, non-empty, free of control characters, does not start with -, is not list, and is unique exactly and case-sensitively; legacy names are shown as they are"
    #[test]
    fn check_name_rejects_a_leading_dash() {
        assert_eq!(check_name("-web", &[]), Err(NameError::LeadingDash));
        assert_eq!(check_name("  --web", &[]), Err(NameError::LeadingDash));
    }

    // sdlint: proves BrowserMenus "a new or changed name is trimmed, non-empty, free of control characters, does not start with -, is not list, and is unique exactly and case-sensitively; legacy names are shown as they are"
    #[test]
    fn check_name_rejects_a_reserved_name() {
        assert_eq!(check_name("list", &[]), Err(NameError::Reserved));
        assert_eq!(check_name(" list ", &[]), Err(NameError::Reserved));
        assert_eq!(RESERVED_NAMES, ["list"]);
    }

    // sdlint: proves BrowserMenus "a new or changed name is trimmed, non-empty, free of control characters, does not start with -, is not list, and is unique exactly and case-sensitively; legacy names are shown as they are"
    #[test]
    fn check_name_rejects_a_taken_name_exactly() {
        assert_eq!(check_name("web", &["web"]), Err(NameError::Taken));
        assert_eq!(check_name(" web ", &["a", "web"]), Err(NameError::Taken));
    }

    #[test]
    fn check_name_accepts_a_name_taken_only_case_insensitively() {
        assert_eq!(check_name("Web", &["web"]), Ok("Web".to_string()));
        assert_eq!(check_name("List", &[]), Ok("List".to_string()));
    }

    #[test]
    fn name_base_of_an_empty_group_name_is_browser() {
        assert_eq!(name_base(""), "browser");
        assert_eq!(name_base("   "), "browser");
    }

    #[test]
    fn name_base_strips_leading_dashes() {
        assert_eq!(name_base("-x"), "x");
        assert_eq!(name_base("- x"), "x");
        assert_eq!(name_base("--"), "browser");
    }

    #[test]
    fn name_base_turns_control_characters_into_spaces() {
        assert_eq!(name_base("a\tb"), "a b");
        assert_eq!(name_base("\na\nb\n"), "a b");
    }

    #[test]
    fn name_base_of_a_reserved_name_is_browser() {
        assert_eq!(name_base("list"), "browser");
        assert_eq!(name_base(" -list"), "browser");
        assert_eq!(name_base("web"), "web");
    }

    #[test]
    fn auto_name_takes_a_free_base() {
        assert_eq!(auto_name("web", &["other"]), "web");
    }

    #[test]
    fn auto_name_numbers_a_taken_base() {
        assert_eq!(auto_name("web", &["web"]), "web 2");
    }

    #[test]
    fn auto_name_skips_taken_numbers() {
        assert_eq!(auto_name("web", &["web 2", "web", "web 3"]), "web 4");
        assert_eq!(auto_name("web", &["web", "web 3"]), "web 2");
    }

    #[test]
    fn display_name_shows_an_empty_name_by_uuid() {
        let uuid = "0123456789abcdef";
        assert_eq!(display_name("web", uuid), "web");
        assert_eq!(display_name("", uuid), "browser 01234567");
        assert_eq!(display_name("  ", uuid), "browser 01234567");
        assert_eq!(display_name("", "abc"), "browser abc");
    }

    // sdlint: proves PaneHost "in the active group the home's tab is titled with · home; every tab carries its origin group's dot, grey without one, and a persistent one the lock"
    #[test]
    fn tab_title_marks_the_home() {
        let uuid = "0123456789abcdef";
        assert_eq!(tab_title("web", uuid, false), "web");
        assert_eq!(tab_title("web", uuid, true), "web · home");
        assert_eq!(tab_title("", uuid, false), "browser 01234567");
        assert_eq!(tab_title("", uuid, true), "browser 01234567 · home");
    }

    fn candidate(uuid: &str, name: &str, persistent: bool, doomed: bool) -> HomeCandidate {
        HomeCandidate {
            uuid: uuid.into(),
            name: name.into(),
            persistent,
            doomed,
        }
    }

    #[test]
    fn home_candidates_are_every_model_by_uuid_with_its_kind_and_doom() {
        let with = |uuid: &str, name: &str| Identity {
            uuid: uuid.into(),
            ..named(name)
        };
        let models: std::collections::HashMap<String, BrowserModel> = [
            p_model(with("c", "web"), Baseline::None, ready()),
            e_model(with("a", "web"), e_ready()),
            p_model(
                with("b", "doc"),
                Baseline::None,
                stopping(AfterStop::Delete),
            ),
            p_model(with("d", "x"), Baseline::None, PersistentLife::Stopped),
        ]
        .into_iter()
        .map(|model| (model.id().uuid.clone(), model))
        .collect();
        assert_eq!(
            home_candidates(&models),
            vec![
                candidate("a", "web", false, false),
                candidate("b", "doc", true, true),
                candidate("c", "web", true, false),
                candidate("d", "x", true, false),
            ]
        );
    }

    // sdlint: proves HomeLinks "a group that needs a home adopts the first persistent, non-doomed browser named exactly its name base, running or not; a group without a real name, and any group without such a browser, gets a new ephemeral one with a free name, never one a queued New browser waits for"
    #[test]
    fn home_choice_adopts_a_persistent_browser_of_the_exact_name() {
        // `HomeCandidate` does not say whether a browser runs: a stopped
        // and a running persistent browser are adopted alike.
        let browsers = [
            candidate("a", "Web", true, false),
            candidate("b", "web", true, false),
        ];
        assert_eq!(
            home_choice("web", &browsers, &[]),
            HomeChoice::Adopt("b".into())
        );
        assert_eq!(
            home_choice(" web ", &browsers, &[]),
            HomeChoice::Adopt("b".into())
        );
    }

    // sdlint: proves HomeLinks "a group that needs a home adopts the first persistent, non-doomed browser named exactly its name base, running or not; a group without a real name, and any group without such a browser, gets a new ephemeral one with a free name, never one a queued New browser waits for"
    #[test]
    fn home_choice_ignores_an_ephemeral_browser_of_the_name() {
        let browsers = [candidate("a", "web", false, false)];
        assert_eq!(
            home_choice("web", &browsers, &[]),
            HomeChoice::Create("web 2".into())
        );
    }

    #[test]
    fn home_choice_ignores_a_doomed_browser_of_the_name() {
        let browsers = [candidate("a", "web", true, true)];
        assert_eq!(
            home_choice("web", &browsers, &[]),
            HomeChoice::Create("web 2".into())
        );
    }

    // sdlint: proves HomeLinks "a group that needs a home adopts the first persistent, non-doomed browser named exactly its name base, running or not; a group without a real name, and any group without such a browser, gets a new ephemeral one with a free name, never one a queued New browser waits for"
    #[test]
    fn home_choice_without_a_match_creates_an_auto_name() {
        let browsers = [candidate("a", "other", true, false)];
        assert_eq!(
            home_choice("web", &browsers, &[]),
            HomeChoice::Create("web".into())
        );
        assert_eq!(
            home_choice("web", &[], &[]),
            HomeChoice::Create("web".into())
        );
    }

    // sdlint: proves HomeLinks "a group that needs a home adopts the first persistent, non-doomed browser named exactly its name base, running or not; a group without a real name, and any group without such a browser, gets a new ephemeral one with a free name, never one a queued New browser waits for"
    #[test]
    fn home_choice_leaves_the_name_of_a_queued_new_browser_free() {
        let browsers = [candidate("a", "web", false, false)];
        assert_eq!(
            home_choice("web", &browsers, &["web 2"]),
            HomeChoice::Create("web 3".into())
        );
        assert_eq!(
            home_choice("web", &[], &["web"]),
            HomeChoice::Create("web 2".into())
        );
    }

    // sdlint: proves HomeLinks "a home start keeps a linked browser with a model, else adopts or creates one, even another group's home"
    #[test]
    fn a_home_start_keeps_a_linked_browser_with_a_model_else_chooses() {
        let has_model = |uuid: &str| uuid == "h";
        let choose = || HomeChoice::Create("web".into());
        assert_eq!(
            home_start(Some("h"), has_model, choose),
            HomeChoice::Adopt("h".into())
        );
        // A link to a browser without a model is no home.
        assert_eq!(
            home_start(Some("gone"), has_model, choose),
            HomeChoice::Create("web".into())
        );
        assert_eq!(
            home_start(None, has_model, choose),
            HomeChoice::Create("web".into())
        );
        // The choice may adopt a browser that is another group's home.
        let shared = || HomeChoice::Adopt("h".into());
        assert_eq!(
            home_start(None, has_model, shared),
            HomeChoice::Adopt("h".into())
        );
    }

    // sdlint: proves EndpointFanOut "a home start sets a ready home's endpoint at once, else on its PublishEndpoint; a lost home's is unset"
    #[test]
    fn a_home_start_starts_a_stopped_home_and_publishes_a_ready_one_at_once() {
        assert_eq!(home_start_step(RunState::Stopped), HomeStartStep::Start);
        assert_eq!(
            home_start_step(RunState::Ready(endpoint(9222))),
            HomeStartStep::SetEndpoint(endpoint(9222))
        );
        assert_eq!(
            home_start_step(RunState::Coming),
            HomeStartStep::AwaitEndpoint
        );
        assert_eq!(home_start_step(RunState::Going), HomeStartStep::Nothing);
    }

    // sdlint: proves EndpointFanOut "a home start sets a ready home's endpoint at once, else on its PublishEndpoint; a lost home's is unset"
    // sdlint: proves HomeLinks "a home is lost when its browser is gone or doomed; a stopped persistent home is kept"
    #[test]
    fn a_home_is_lost_when_its_browser_is_gone_or_doomed_and_kept_while_stopped() {
        let homes = [(1, Some("u1")), (2, Some("x")), (3, Some("u1")), (4, None)];
        let stopped = p_model(identity(), Baseline::Saved, PersistentLife::Stopped);
        let doomed = p_model(identity(), Baseline::Saved, stopping(AfterStop::Delete));
        let ready = e_model(identity(), e_ready());
        assert_eq!(homes_lost(None, &homes, "u1"), vec![1, 3]);
        assert_eq!(homes_lost(Some(&doomed), &homes, "u1"), vec![1, 3]);
        assert!(homes_lost(Some(&stopped), &homes, "u1").is_empty());
        assert!(homes_lost(Some(&ready), &homes, "u1").is_empty());
        assert!(homes_lost(None, &homes, "nobody").is_empty());
    }

    #[test]
    fn home_choice_with_two_adoptable_browsers_takes_the_first() {
        let browsers = [
            candidate("z", "web", true, false),
            candidate("a", "web", true, false),
        ];
        assert_eq!(
            home_choice("web", &browsers, &[]),
            HomeChoice::Adopt("z".into())
        );
    }

    // sdlint: proves HomeLinks "a group that needs a home adopts the first persistent, non-doomed browser named exactly its name base, running or not; a group without a real name, and any group without such a browser, gets a new ephemeral one with a free name, never one a queued New browser waits for"
    #[test]
    fn home_choice_for_an_unnamed_group_never_adopts() {
        // A new group has an empty name: adopting the persistent `browser`
        // would hand one group's saved logins to every unnamed group.
        assert_eq!(
            home_choice("", &[], &[]),
            HomeChoice::Create("browser".into())
        );
        let browsers = [candidate("a", "browser", true, false)];
        assert_eq!(
            home_choice("", &browsers, &[]),
            HomeChoice::Create("browser 2".into())
        );
        assert_eq!(
            home_choice("  ", &browsers, &[]),
            HomeChoice::Create("browser 2".into())
        );
        let browsers = [candidate("a", "browser", false, false)];
        assert_eq!(
            home_choice("", &browsers, &[]),
            HomeChoice::Create("browser 2".into())
        );
    }

    #[test]
    fn home_choice_for_a_reserved_group_name_never_adopts() {
        let browsers = [candidate("a", "browser", true, false)];
        assert_eq!(
            home_choice("list", &browsers, &[]),
            HomeChoice::Create("browser 2".into())
        );
    }

    #[test]
    fn home_choice_for_a_group_named_browser_adopts_its_browser() {
        let browsers = [candidate("a", "browser", true, false)];
        assert_eq!(
            home_choice("browser", &browsers, &[]),
            HomeChoice::Adopt("a".into())
        );
    }

    fn start(uuid: &str, name: &str, origin: Option<&str>) -> StartEntry {
        StartEntry {
            uuid: uuid.into(),
            name: name.into(),
            origin: origin.map(Into::into),
        }
    }

    fn section(label: &str, entries: Vec<StartEntry>) -> StartSection {
        StartSection {
            label: label.into(),
            entries,
        }
    }

    fn groups_of(groups: &[(&str, &str)]) -> Vec<(String, String)> {
        groups
            .iter()
            .map(|(uuid, name)| (uuid.to_string(), name.to_string()))
            .collect()
    }

    // sdlint: proves BrowserMenus "the start menu lists stopped persistent browsers by origin group in sidebar order, then No group, by name then uuid; New browser comes first; the header popover carries the same menu"
    #[test]
    fn start_menu_has_sections_in_group_order_then_no_group() {
        let groups = groups_of(&[("g2", "second"), ("g1", "first")]);
        let entries = vec![
            start("b1", "a", Some("g1")),
            start("b2", "b", None),
            start("b3", "c", Some("g2")),
        ];
        assert_eq!(
            start_menu(entries, &groups),
            vec![
                section("second", vec![start("b3", "c", Some("g2"))]),
                section("first", vec![start("b1", "a", Some("g1"))]),
                section("No group", vec![start("b2", "b", None)]),
            ]
        );
    }

    #[test]
    fn start_menu_puts_a_pruned_origin_under_no_group() {
        let groups = groups_of(&[("g1", "first")]);
        let entries = vec![start("b1", "a", Some("gone"))];
        assert_eq!(
            start_menu(entries, &groups),
            vec![section("No group", vec![start("b1", "a", Some("gone"))])]
        );
    }

    // sdlint: proves BrowserMenus "the start menu lists stopped persistent browsers by origin group in sidebar order, then No group, by name then uuid; New browser comes first; the header popover carries the same menu"
    #[test]
    fn start_menu_sorts_a_section_by_name_then_uuid() {
        let groups = groups_of(&[("g1", "first")]);
        let entries = vec![
            start("b3", "web", Some("g1")),
            start("b1", "x", Some("g1")),
            start("b2", "web", Some("g1")),
            start("b0", "a", Some("g1")),
        ];
        assert_eq!(
            start_menu(entries, &groups),
            vec![section(
                "first",
                vec![
                    start("b0", "a", Some("g1")),
                    start("b2", "web", Some("g1")),
                    start("b3", "web", Some("g1")),
                    start("b1", "x", Some("g1")),
                ]
            )]
        );
    }

    #[test]
    fn start_menu_omits_empty_sections() {
        let groups = groups_of(&[("g1", "first"), ("g2", "second")]);
        assert_eq!(start_menu(vec![], &groups), vec![]);
        let entries = vec![start("b1", "a", Some("g2"))];
        assert_eq!(
            start_menu(entries, &groups),
            vec![section("second", vec![start("b1", "a", Some("g2"))])]
        );
    }

    #[test]
    fn start_menu_labels_an_unnamed_group() {
        let groups = groups_of(&[("g1", "")]);
        let entries = vec![start("b1", "a", Some("g1"))];
        assert_eq!(
            start_menu(entries, &groups),
            vec![section("Unnamed group", vec![start("b1", "a", Some("g1"))])]
        );
    }

    #[test]
    fn name_error_messages_say_what_is_wrong() {
        assert_eq!(NameError::Empty.message(), "Enter a name.");
        assert_eq!(
            NameError::ControlChar.message(),
            "A name cannot hold tabs, line breaks or other control characters."
        );
        assert_eq!(
            NameError::LeadingDash.message(),
            "A name cannot start with \"-\"."
        );
        assert_eq!(
            NameError::Reserved.message(),
            "\"list\" is reserved for `kabelsalat browser list`."
        );
        assert_eq!(
            NameError::Taken.message(),
            "Another browser already has this name."
        );
    }

    fn models_of(models: Vec<BrowserModel>) -> std::collections::HashMap<String, BrowserModel> {
        models
            .into_iter()
            .map(|model| (model.id().uuid.clone(), model))
            .collect()
    }

    fn with_uuid(uuid: &str, name: &str, origin: Option<&str>) -> Identity {
        Identity {
            uuid: uuid.into(),
            origin_group: origin.map(Into::into),
            ..named(name)
        }
    }

    fn info(
        uuid: &str,
        name: &str,
        origin: Option<&str>,
        persistent: bool,
        run: crate::cli::BrowserRun,
    ) -> crate::cli::BrowserInfo {
        crate::cli::BrowserInfo {
            uuid: uuid.into(),
            name: name.into(),
            origin: origin.map(Into::into),
            persistent,
            run,
        }
    }

    // sdlint: proves BrowserCli "the snapshot holds every browser with a model, doomed ones included, in strip order, then stopped ones in start-menu order, then the rest; it is republished after every browser change"
    #[test]
    fn cli_browsers_maps_each_run_state() {
        use crate::cli::BrowserRun;
        let models = models_of(vec![
            p_model(with_uuid("a", "web", Some("g1")), Baseline::None, ready()),
            e_model(
                with_uuid("b", "doc", None),
                EphemeralLife::Starting { token: T },
            ),
            p_model(
                with_uuid("c", "old", Some("g1")),
                Baseline::None,
                stopping(AfterStop::Delete),
            ),
            p_model(
                with_uuid("d", "kept", None),
                Baseline::None,
                PersistentLife::Stopped,
            ),
        ]);
        let strip = ["a".to_string(), "b".to_string(), "c".to_string()];
        let groups = groups_of(&[("g1", "first")]);
        assert_eq!(
            cli_browsers(&models, &strip, &groups),
            vec![
                info(
                    "a",
                    "web",
                    Some("g1"),
                    true,
                    BrowserRun::Ready("http://127.0.0.1:9222".into())
                ),
                info("b", "doc", None, false, BrowserRun::Coming),
                info("c", "old", Some("g1"), true, BrowserRun::Going),
                info("d", "kept", None, true, BrowserRun::Stopped),
            ]
        );
    }

    // sdlint: proves BrowserCli "the snapshot holds every browser with a model, doomed ones included, in strip order, then stopped ones in start-menu order, then the rest; it is republished after every browser change"
    #[test]
    fn cli_browsers_lists_the_strip_then_the_start_menu_then_the_rest() {
        let models = models_of(vec![
            p_model(with_uuid("s1", "z", None), Baseline::None, ready()),
            e_model(with_uuid("s2", "a", None), e_ready()),
            p_model(
                with_uuid("m1", "b", None),
                Baseline::None,
                PersistentLife::Stopped,
            ),
            p_model(
                with_uuid("m2", "y", Some("g1")),
                Baseline::None,
                PersistentLife::Stopped,
            ),
            // Neither in the strip nor stopped: after both, by name.
            p_model(
                with_uuid("r2", "r", None),
                Baseline::None,
                stopping(AfterStop::Delete),
            ),
            e_model(
                with_uuid("r1", "q", None),
                EphemeralLife::Starting { token: T },
            ),
        ]);
        // The strip order wins over names; a strip entry without a model is
        // skipped.
        let strip = ["s1".to_string(), "gone".to_string(), "s2".to_string()];
        let groups = groups_of(&[("g1", "first")]);
        let order: Vec<String> = cli_browsers(&models, &strip, &groups)
            .into_iter()
            .map(|b| b.uuid)
            .collect();
        assert_eq!(order, vec!["s1", "s2", "m2", "m1", "r1", "r2"]);
    }

    #[test]
    fn cli_browsers_lists_a_stopping_browser_in_the_strip_once() {
        let models = models_of(vec![
            p_model(
                with_uuid("s1", "web", None),
                Baseline::None,
                stopping(AfterStop::Stay),
            ),
            p_model(
                with_uuid("m1", "b", None),
                Baseline::None,
                PersistentLife::Stopped,
            ),
        ]);
        let order: Vec<String> = cli_browsers(&models, &["s1".to_string()], &[])
            .into_iter()
            .map(|b| b.uuid)
            .collect();
        assert_eq!(order, vec!["s1", "m1"]);
    }

    #[test]
    fn taken_names_are_every_models_name_but_the_excepted_one() {
        let models = models_of(vec![
            p_model(with_uuid("a", "web", None), Baseline::None, ready()),
            e_model(with_uuid("b", "doc", None), e_ready()),
            p_model(
                with_uuid("c", "old", None),
                Baseline::None,
                stopping(AfterStop::Delete),
            ),
        ]);
        let mut all = taken_names(&models, None);
        all.sort_unstable();
        assert_eq!(all, vec!["doc", "old", "web"]);
        let mut renamed = taken_names(&models, Some("a"));
        renamed.sort_unstable();
        assert_eq!(renamed, vec!["doc", "old"]);
    }

    #[test]
    fn start_entries_are_the_stopped_persistent_browsers() {
        let models = models_of(vec![
            p_model(
                with_uuid("a", "web", Some("g1")),
                Baseline::None,
                PersistentLife::Stopped,
            ),
            p_model(
                with_uuid("b", "stay", None),
                Baseline::Saved,
                stopping(AfterStop::Stay),
            ),
            p_model(with_uuid("c", "up", None), Baseline::None, ready()),
            p_model(
                with_uuid("d", "gone", None),
                Baseline::None,
                stopping(AfterStop::Delete),
            ),
            e_model(with_uuid("e", "eph", None), e_ready()),
        ]);
        let mut entries = start_entries(&models);
        entries.sort_by(|x, y| x.uuid.cmp(&y.uuid));
        assert_eq!(
            entries,
            vec![start("a", "web", Some("g1")), start("b", "stay", None)]
        );
    }

    #[test]
    fn submenu_entries_are_the_offered_tab_menu_entries_without_close() {
        let full = Menu {
            save: SaveEntry::Update,
            reset: true,
            delete: true,
            close: true,
            lock: true,
            rename: true,
        };
        assert_eq!(
            submenu_entries(&full),
            vec![
                MenuEntry::Rename,
                MenuEntry::UpdateBaseline,
                MenuEntry::Reset,
                MenuEntry::Delete,
            ]
        );
        let gated = full.gated(false);
        assert_eq!(submenu_entries(&gated), vec![MenuEntry::Rename]);
        let stopped = p_model(named("web"), Baseline::None, PersistentLife::Stopped).menu();
        assert_eq!(
            submenu_entries(&stopped),
            vec![
                MenuEntry::Rename,
                MenuEntry::SaveBaseline,
                MenuEntry::Delete
            ]
        );
    }
}
