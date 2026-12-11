//! Pure helpers for the persistent browser profiles: incarnation tokens,
//! the SingletonLock owner check and the spawn gate.

use std::path::Path;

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
}
