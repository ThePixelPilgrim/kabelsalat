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
            r#"{"uuid":"u1","name":"n","origin_group":null,"migrated_from":null,"persistence":"persistent"}"#,
        )
        .unwrap();
        assert_eq!(read_meta(&dir), MetaRead::Ok(meta("u1", "n", None, None)));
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
}
