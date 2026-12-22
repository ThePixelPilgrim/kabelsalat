//! Per-group browser pane: a klamottenkiste `WaylandPane` plus the Chromium
//! process hosted inside it, owned as one unit, and the process and file work
//! around it: stopping, orphan reaping, the start-up sweep and migration of
//! the browser directories `crate::browsers` plans.
//!
//! Nothing else spawns a browser. The one `WaylandPane` that leaves this
//! module is a stopping browser's pane (`BrowserParts::pane`), which `app.rs`
//! keeps alive until its Chromium is gone and then closes.
//! Every fallible path returns `Result`; stopping a browser never panics.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use klamottenkiste::WaylandPane;
use relm4::gtk::prelude::WidgetExt;

use crate::browsers::{
    MetaRead, MigrationStep, OLD_ROOT, Scan, StartFacts, StartStep, SweepStep, TRASH_PREFIX,
    browser_dir, profile_old_path, profile_path, read_meta, start_step, valid_old_name, write_meta,
};

/// A captured pane frame and why a capture failed. Re-exported so the rest of
/// the app can name them without reaching into klamottenkiste itself.
pub use klamottenkiste::{CaptureError, CapturedFrame};

/// Chromium binaries tried at spawn time, in order.
pub const BROWSER_CANDIDATES: &[&str] = &["chromium", "chromium-browser", "google-chrome"];

/// Sentinel Chromium looks for in a user-data-dir to decide whether this is a
/// first run. Its presence — not its contents — is what matters.
const FIRST_RUN_SENTINEL: &str = "First Run";

/// Chromium's default profile directory inside a user-data-dir.
const DEFAULT_PROFILE_SUBDIR: &str = "Default";

/// The profile's settings file, read once at startup and rewritten by Chromium.
const PREFERENCES_FILE: &str = "Preferences";

/// Settings a new pane profile starts with. Chromium merges anything absent from
/// its own defaults, so this stays to what an embedded pane actually needs:
///
/// * no default-browser prompt — this browser lives in a terminal group and is
///   nobody's system default;
/// * the welcome page already seen, so a restored group opens on its own page;
/// * notification permission prompts denied by default — a pane cannot usefully
///   grant them, so they are pure interruption.
const DEFAULT_PREFERENCES: &str = r#"{
  "browser": {
    "check_default_browser": false,
    "has_seen_welcome_page": true
  },
  "profile": {
    "default_content_setting_values": {
      "notifications": 2
    }
  }
}
"#;

/// How long Chromium gets to exit after `SIGTERM` before its process group is
/// `SIGKILL`ed: long enough to flush cookies and the session file.
///
/// Only ever waited out off the GTK thread ([`stop_in_background`]) or at app
/// exit ([`stop_all_at_exit`]), where the window is closing anyway.
pub const BROWSER_STOP_GRACE: Duration = Duration::from_secs(3);

/// Poll interval while waiting out a grace period.
const TERM_POLL: Duration = Duration::from_millis(5);

/// Everything that can go wrong bringing a browser up.
#[derive(Debug)]
pub enum BrowserError {
    /// The nested compositor did not come up (no DRM render node, no EGL, ...).
    Compositor(String),
    /// None of [`BROWSER_CANDIDATES`] was found on `PATH`.
    NoBinary,
    /// The profile directory could not be created.
    Profile(std::io::Error),
    /// A migration rename still owed for this browser, `old` to `target`,
    /// failed; it was not started, so its old profile is not cut off by a
    /// fresh one.
    Migration {
        old: PathBuf,
        target: PathBuf,
        error: std::io::Error,
    },
    /// The browser directory (the path) holds `profile.old` without
    /// `profile/`, and renaming it back failed; the browser was not started,
    /// so no fresh profile is made next to the set-aside one.
    Restore(PathBuf, std::io::Error),
    /// `Command::spawn` failed.
    Spawn(std::io::Error),
}

impl fmt::Display for BrowserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Compositor(msg) => {
                write!(f, "The browser compositor could not start: {msg}")
            }
            Self::NoBinary => write!(
                f,
                "No Chromium binary found. Tried: {}.",
                BROWSER_CANDIDATES.join(", ")
            ),
            Self::Profile(err) => {
                write!(
                    f,
                    "The browser profile directory could not be created: {err}"
                )
            }
            Self::Migration { old, target, error } => f.write_str(
                &crate::browsers::migration_failure_text(old, target, &error.to_string()),
            ),
            Self::Restore(dir, err) => write!(
                f,
                "The browser's profile in {} was set aside as profile.old and \
                 could not be put back: {err}. Nothing was deleted, and the browser \
                 was not started.",
                dir.display()
            ),
            Self::Spawn(err) => write!(f, "Chromium could not be started: {err}"),
        }
    }
}

impl std::error::Error for BrowserError {}

/// Schemes a group's default URL may use, lowercase. Anything else is refused:
/// a browser pane opens pages, and these are the only forms Chromium is asked
/// to treat as one here.
pub const DEFAULT_URL_SCHEMES: &[&str] = &["http", "https", "file"];

/// Scheme kabelsalat assumes when the user types a bare host, so
/// `localhost:3000` works the way it does in an address bar.
const IMPLIED_SCHEME: &str = "http";

/// Why a group's default URL was refused. Its [`Display`](fmt::Display) text is
/// what the group settings dialog shows under the entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultUrlError {
    /// Starts with `-`, so Chromium would read it as a command-line flag.
    LooksLikeFlag,
    /// A `scheme://` that is not one of [`DEFAULT_URL_SCHEMES`].
    UnsupportedScheme(String),
    /// Structurally not a URL: interior whitespace, or nothing where the host
    /// (`http`/`https`) or the path (`file`) has to be.
    NotAUrl,
}

impl fmt::Display for DefaultUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LooksLikeFlag => write!(
                f,
                "A URL cannot start with “-”: the browser would read it as a command-line flag."
            ),
            Self::UnsupportedScheme(scheme) => write!(
                f,
                "“{scheme}://” is not supported. Use {}.",
                DEFAULT_URL_SCHEMES
                    .iter()
                    .map(|s| format!("{s}://"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::NotAUrl => write!(
                f,
                "That is not a URL. Try something like localhost:3000, \
                 https://example.org or file:///home/you/notes.html."
            ),
        }
    }
}

impl std::error::Error for DefaultUrlError {}

/// Validate and canonicalize a group's default URL.
///
/// `Ok(None)` means "no default URL" — the empty input is how the setting is
/// cleared, so an empty string is a valid answer rather than an error. The
/// returned string has its scheme lowercased and the rest kept exactly as
/// typed; a bare host gains an implied `http://`, the way an address bar does
/// it.
///
/// Pure: no filesystem, no network, no reachability check. Anything a browser
/// cannot load is Chromium's error page, not this function's business. The one
/// thing it exists to make impossible is a value that reaches Chromium as a
/// *flag* instead of a URL — which is why it also runs again at spawn time,
/// against whatever `state.json` happens to contain.
///
/// Deliberate limits of a hand-rolled parser: IPv6 literals and userinfo pass
/// through untouched, and no percent-encoding, punycode or path normalization
/// happens.
pub fn normalize_default_url(input: &str) -> Result<Option<String>, DefaultUrlError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    // Before anything else: this is the case the whole helper exists for.
    if trimmed.starts_with('-') {
        return Err(DefaultUrlError::LooksLikeFlag);
    }
    // Whitespace inside would split into more than one Chromium argument.
    if trimmed.chars().any(char::is_whitespace) {
        return Err(DefaultUrlError::NotAUrl);
    }

    // No `scheme://` at all: assume one, then apply the same rules.
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return normalize_default_url(&format!("{IMPLIED_SCHEME}://{trimmed}"));
    };
    let scheme = scheme.to_ascii_lowercase();
    if !DEFAULT_URL_SCHEMES.contains(&scheme.as_str()) {
        return Err(DefaultUrlError::UnsupportedScheme(scheme));
    }

    // The requirement is per scheme: `file:///home/c/notes.html` has no host by
    // construction — everything after `://` is its path, and that is what has
    // to be there. For http/https it is the host that must not be empty.
    if scheme == "file" {
        if rest.is_empty() {
            return Err(DefaultUrlError::NotAUrl);
        }
    } else {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        if host.is_empty() {
            return Err(DefaultUrlError::NotAUrl);
        }
    }

    Ok(Some(format!("{scheme}://{rest}")))
}

// sdlint: implements ProcessLayer
/// A live browser: the pane widget, the Chromium process, and its profile dir.
///
/// The only way to stop one is [`Browser::into_parts`], whose parts go to
/// [`stop_in_background`], [`reap_dead`] or [`stop_all_at_exit`]. Dropping a
/// `Browser` whole is a bug path: `Drop` kills it at once ([`kill_now`]) and
/// deletes nothing.
///
/// Every field added here must also be read out in [`Browser::into_parts`]:
/// that function bypasses `Drop`, so a field it skips is leaked.
pub struct Browser {
    pane: WaylandPane,
    child: Child,
    profile: PathBuf,
    /// The registry `spawn` put the child's pid in; `Drop` takes it out.
    pids: LivePids,
    /// The candidate name of the binary this incarnation runs.
    binary: String,
}

/// A [`Browser`] taken apart to be stopped: the pane must outlive the process
/// (closing it first would crash Chromium instead of letting it exit cleanly),
/// so the caller closes it only once `child` is gone.
pub struct BrowserParts {
    pub pane: WaylandPane,
    pub child: Child,
}

impl Browser {
    /// Create a pane, then launch Chromium into its Wayland socket.
    ///
    /// `profile` is Chromium's `--user-data-dir`, a browser directory's
    /// `profile/` (see [`spawn_existing`]); it is created with mode 0700 if
    /// missing. On any failure the pane is torn down before returning, so no
    /// blank pane is ever left behind, and a profile directory this call
    /// created is rolled back.
    ///
    /// `default_url` is the group's configured start page. It is used only for a
    /// launch into a profile this call creates, and an unusable value is dropped
    /// rather than turned into an error: a bad default URL costs a start page,
    /// never a browser.
    ///
    /// The child's pid goes into `pids` until it is reaped.
    ///
    /// `port` is the remote-debugging port to ask for; `None` lets Chromium
    /// pick one. `binary` is the candidate name the browser is pinned to
    /// ([`resolve_pinned_in`]); [`Browser::binary`] reports the one used.
    pub fn spawn(
        profile: &Path,
        default_url: Option<&str>,
        pids: &LivePids,
        port: Option<u16>,
        binary: Option<&str>,
    ) -> Result<Self, BrowserError> {
        let pane = WaylandPane::new();
        // `wayland_socket() == None` is the startup-failure signal; the message
        // (if any) lives in `startup_error()`.
        let socket = match pane.wayland_socket() {
            Some(socket) => socket,
            None => {
                let msg = pane
                    .startup_error()
                    .unwrap_or_else(|| "no Wayland socket was advertised".to_string());
                pane.close();
                return Err(BrowserError::Compositor(msg));
            }
        };

        let (binary_name, binary) = match resolve_pinned(binary) {
            Some(found) => found,
            None => {
                pane.close();
                return Err(BrowserError::NoBinary);
            }
        };

        let profile = profile.to_path_buf();
        // Remember whether the directory was already there, so a later failure
        // only rolls back a directory *this* call created.
        let profile_existed = profile.is_dir();
        if let Err(err) = create_profile_dir(&profile) {
            pane.close();
            return Err(BrowserError::Profile(err));
        }
        // Only a profile this call created: seeding an existing one would throw
        // away settings the user made inside the pane.
        if !profile_existed && let Err(err) = seed_profile(&profile) {
            pane.close();
            let _ = remove_profile(&profile);
            return Err(BrowserError::Profile(err));
        }

        let mut command = Command::new(&binary);
        command
            .arg("--ozone-platform=wayland")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--restore-last-session")
            // The first-run wizard is for someone setting up a browser, not for a
            // pane in a terminal: the group's browser should come up on the page
            // the user wanted, not on a welcome flow.
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            // A stop gives Chromium `BROWSER_STOP_GRACE` and then kills it, and a death
            // or a crash of this app ends it uncleanly, so it can record an unclean exit
            // and offer to restore pages on the next start. That prompt is an artefact
            // of how this app stops it, not something the user did — and
            // `--restore-last-session` already brings the tabs back.
            .arg("--hide-crash-restore-bubble")
            // Port 0: Chromium binds a free port and writes it (plus the
            // browser websocket path) to <profile>/DevToolsActivePort.
            .arg(debugging_port_arg(port))
            .env("WAYLAND_DISPLAY", &socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Only a profile this call created: an existing one has a session that
        // `--restore-last-session` brings back, and the group's default URL would
        // pile a duplicate tab on top of it every crash and every restart.
        // Re-validated here rather than trusted: `state.json` is user-editable, and
        // a value beginning with `-` would reach Chromium as a *flag*, not a URL.
        if !profile_existed
            && let Ok(Some(url)) = normalize_default_url(default_url.unwrap_or_default())
        {
            command.arg(url);
        }
        // Chromium is a process *tree* (zygote, GPU process, one renderer per
        // tab). Signalling the direct pid alone leaves those behind, so the
        // whole tree gets its own process group and is signalled with
        // `killpg` when it is stopped.
        isolate_process_group(&mut command);

        // The file outlives the process that wrote it, so a stale copy cannot
        // be told apart from a fresh one by inspection. Deleting it here means
        // only the process spawned below can recreate it, which turns "is this
        // file current?" into a structural guarantee.
        let _ = std::fs::remove_file(devtools_port_path(&profile));

        let child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                pane.close();
                if !profile_existed {
                    // Nothing ever ran in it: leave no empty profile behind.
                    let _ = remove_profile(&profile);
                }
                return Err(BrowserError::Spawn(err));
            }
        };

        pids.insert(child.id());
        pane.set_hexpand(true);
        pane.set_vexpand(true);

        Ok(Self {
            pane,
            child,
            profile,
            pids: pids.clone(),
            binary: binary_name,
        })
    }

    /// The candidate name of the Chromium binary actually used.
    pub fn binary(&self) -> &str {
        &self.binary
    }

    /// Take the browser apart without stopping anything: the caller now owns
    /// the process and the pane and must stop the one before closing the other.
    pub fn into_parts(self) -> BrowserParts {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: `this` is never used again and its `Drop` never runs, so
        // every field is read out exactly once; the fields not handed on are
        // dropped here, so nothing leaks.
        let (pane, child, profile, pids, binary) = unsafe {
            (
                std::ptr::read(&this.pane),
                std::ptr::read(&this.child),
                std::ptr::read(&this.profile),
                std::ptr::read(&this.pids),
                std::ptr::read(&this.binary),
            )
        };
        drop((profile, pids, binary));
        BrowserParts { pane, child }
    }

    /// The widget to parent into the layout.
    pub fn widget(&self) -> &WaylandPane {
        &self.pane
    }

    /// Is the pane's compositor still running, i.e. is there anything left to
    /// render a frame? Says nothing about the hosted Chromium, which has its
    /// own answer in [`Browser::has_exited`].
    pub fn is_running(&self) -> bool {
        self.pane.is_running()
    }

    /// Ask the pane for a freshly rendered frame of what it shows.
    ///
    /// `callback` runs on the GTK main context, exactly once, failures
    /// included; the GTK thread never blocks on the readback. Works while the
    /// pane is hidden — the offscreen framebuffer does not care about widget
    /// visibility.
    pub fn capture_frame<F>(&self, callback: F)
    where
        F: FnOnce(Result<CapturedFrame, CaptureError>) + 'static,
    {
        self.pane.capture_frame(callback);
    }

    /// Has the hosted Chromium exited? `Ok(true)` means it is gone.
    ///
    /// klamottenkiste cannot report this (`is_running()` describes the
    /// compositor only), so the caller polls this on a timer.
    pub fn has_exited(&mut self) -> Result<bool, std::io::Error> {
        Ok(self.child.try_wait()?.is_some())
    }

    /// The profile directory backing this browser.
    pub fn profile(&self) -> &Path {
        &self.profile
    }
}

/// Put `command` into its own process group, so its whole process tree can be
/// signalled as a unit with `killpg(2)`.
///
/// Used for every browser spawn, and available to callers that want the same
/// guarantee. A no-op off unix, where there are no process groups.
pub fn isolate_process_group(command: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // `0` means "a new group whose id is the child's pid", i.e. the child
        // becomes the group leader, so `pgid == child.id()`.
        command.process_group(0);
    }
    command
}

/// Send `signal` to `pid`'s whole process group, falling back to the single
/// process if there is no such group.
///
/// The caller must know that `pid` still names the process it means, since
/// the fallback `kill` reaches a bare pid. Two kinds of caller do: for an
/// unreaped child of ours, which cannot have been recycled, and which is a
/// group leader (see [`isolate_process_group`]) so its pgid equals its pid;
/// and `reap_orphans_in`, for an orphan that is *not* our child, whose argv
/// `lock_owner` checked against the profile just before. A process that was
/// *not* spawned into its own group has no group of that id, `killpg` fails
/// with `ESRCH`, and the fallback `kill` reaches it directly. Every error —
/// `ESRCH` above all — is deliberately ignored: nothing to signal is success.
#[cfg(unix)]
fn signal_group(pid: libc::pid_t, signal: libc::c_int) {
    if pid <= 0 {
        return;
    }
    // SAFETY: `killpg`/`kill` take plain integers and touch no memory of
    // ours. That `pid` is still the intended process is the caller's
    // guarantee (see above): an unreaped child of ours cannot be recycled,
    // and an orphan's argv was checked by `lock_owner` just before. Both
    // return `-1`/`ESRCH` rather than doing anything when the target is
    // already gone, which is why the return value is discarded.
    let sent = unsafe { libc::killpg(pid, signal) };
    if sent != 0 {
        unsafe {
            libc::kill(pid, signal);
        }
    }
}

/// `SIGKILL` whatever is left of a reaped child's process group.
///
/// Chromium's helper processes survive their parent, so a *gracefully* exited
/// browser can still leave a zygote and a GPU process behind. They are not our
/// children, so they cannot be reaped here — killing them hands them to init,
/// which does. Only `killpg` is used: the leader's pid is already reaped, so
/// signalling it directly could in principle reach a recycled pid, whereas a
/// process *group* with that id only exists while a member of the original
/// group is still alive. For the same reason it is the escalation used on
/// pids that may already have been reaped by someone else
/// ([`stop_all_at_exit`], [`reap_orphans`]).
#[cfg(unix)]
fn kill_group_remnants(pid: libc::pid_t) {
    if pid <= 0 {
        return;
    }
    // SAFETY: see above — a `killpg` whose only failure mode (`ESRCH`, the
    // group is empty) is exactly the expected case and is ignored.
    unsafe {
        libc::killpg(pid, libc::SIGKILL);
    }
}

/// `SIGTERM` every child's process group, wait out a single shared `grace`,
/// then `SIGKILL` the stragglers. Always reaps every child, and never leaves a
/// grandchild behind. Never panics.
///
/// On non-unix there is no graceful signal, so this is a plain kill-and-reap.
pub fn terminate_children(children: &mut [&mut Child], grace: Duration) {
    // `true` once the child has been reaped and needs no further attention.
    let mut done: Vec<bool> = Vec::with_capacity(children.len());
    // Pids are captured before anything is reaped, so the process groups can
    // still be swept afterwards.
    #[cfg(unix)]
    let pids: Vec<libc::pid_t> = children.iter().map(|c| c.id() as libc::pid_t).collect();
    for child in children.iter_mut() {
        done.push(matches!(child.try_wait(), Ok(Some(_))));
    }

    #[cfg(unix)]
    {
        // Children still worth polling. Distinct from `done`: a child whose
        // `try_wait` *errors* stops being polled at once — it can never be
        // observed to exit, so keeping it in the set would make every other
        // child pay the full shared grace for nothing. It is handled by the
        // trailing kill-and-reap instead.
        let mut polling: Vec<bool> = done.iter().map(|done| !*done).collect();

        for (pid, done) in pids.iter().zip(done.iter()) {
            if *done {
                continue;
            }
            signal_group(*pid, libc::SIGTERM);
        }

        let deadline = Instant::now() + grace;
        loop {
            let mut waiting = false;
            for ((child, done), polling) in children
                .iter_mut()
                .zip(done.iter_mut())
                .zip(polling.iter_mut())
            {
                if !*polling {
                    continue;
                }
                match child.try_wait() {
                    Ok(Some(_)) => {
                        *done = true;
                        *polling = false;
                    }
                    // Waiting failed; stop polling and let the kill-and-wait
                    // below deal with it.
                    Err(_) => *polling = false,
                    Ok(None) => waiting = true,
                }
            }
            if !waiting || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(TERM_POLL);
        }
    }

    // Whatever survived the shared grace period (or every child, off unix).
    for (index, (child, done)) in children.iter_mut().zip(done.iter()).enumerate() {
        if !*done {
            #[cfg(unix)]
            signal_group(pids[index], libc::SIGKILL);
            let _ = child.kill();
            let _ = child.wait();
        }
        // Even a child that exited on its own can have left helpers running.
        #[cfg(unix)]
        kill_group_remnants(pids[index]);
        #[cfg(not(unix))]
        let _ = index;
    }
}

impl Drop for Browser {
    /// Only reached when a `Browser` is dropped without [`Browser::into_parts`]
    /// — a bug or a panic path. Never blocks and deletes nothing.
    fn drop(&mut self) {
        eprintln!(
            "kabelsalat: browser for {} dropped without a stop; killing it",
            self.profile.display()
        );
        kill_now(&mut self.child, &self.pids);
    }
}

/// Ask `child`'s process group to exit with `SIGTERM`, wait up to `grace` for
/// the child itself, then escalate to `SIGKILL` on the whole group. Always
/// reaps the direct child, so no zombie is left behind, and never leaves a
/// grandchild running. Never panics.
///
/// On non-unix there is no graceful signal, so this is a plain kill-and-reap.
pub fn terminate_child(child: &mut Child, grace: Duration) {
    #[cfg(unix)]
    let pid = child.id() as libc::pid_t;

    // Already dead (and reaped by `try_wait`)? Only its leftovers matter.
    if matches!(child.try_wait(), Ok(Some(_))) {
        #[cfg(unix)]
        kill_group_remnants(pid);
        return;
    }

    #[cfg(unix)]
    {
        signal_group(pid, libc::SIGTERM);

        let deadline = Instant::now() + grace;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => {
                    // Reaped, but its helpers may still be running.
                    kill_group_remnants(pid);
                    return;
                }
                Ok(None) => {}
                // Waiting failed; fall through to kill and one blocking wait.
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(TERM_POLL);
        }

        // Still alive after the grace period: no more patience, and the whole
        // tree goes, not just the process we can wait on.
        signal_group(pid, libc::SIGKILL);
    }

    let _ = child.kill();
    let _ = child.wait();
    #[cfg(unix)]
    kill_group_remnants(pid);
}

/// The pids of the browser children still to be stopped. `spawn` inserts the
/// pid (= the process group id). It is removed once the child is reaped or —
/// in [`kill_now`] — once it is `SIGKILL`ed and either reaped or left an
/// unreaped zombie, which pins the pid. Removal can lag the reap, so a pid in
/// here may already be reaped and recycled: signal it only via `killpg`, whose
/// group id stays allocated while any member of the original group lives.
#[derive(Clone, Default, Debug)]
pub struct LivePids(Arc<Mutex<HashSet<u32>>>);

impl LivePids {
    /// The set, recovering a poisoned lock instead of panicking: the set of
    /// pids stays meaningful whatever a panicking holder was doing.
    fn set(&self) -> std::sync::MutexGuard<'_, HashSet<u32>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn insert(&self, pid: u32) {
        self.set().insert(pid);
    }

    pub fn remove(&self, pid: u32) {
        self.set().remove(&pid);
    }

    pub fn snapshot(&self) -> Vec<u32> {
        self.set().iter().copied().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.set().is_empty()
    }
}

/// Stop a browser's Chromium off the calling thread: a worker
/// (`kabelsalat-browser-stop`) runs [`terminate_child`] with
/// [`BROWSER_STOP_GRACE`], removes the pid from `pids` and then calls
/// `done`. Nothing is deleted here: a browser directory goes by its model's
/// `RemoveDir`.
///
/// If the thread cannot be spawned, the stop happens here without any grace
/// (`stop_without_thread`); the caller is never blocked by a wait.
pub fn stop_in_background(child: Child, pids: LivePids, done: impl FnOnce() + Send + 'static) {
    stop_in_background_with(child, pids, BROWSER_STOP_GRACE, done);
}

/// Everything a stop worker owns.
struct StopJob<F> {
    child: Child,
    pids: LivePids,
    done: F,
}

/// [`stop_in_background`] with the grace as a parameter, so tests need not
/// sit out [`BROWSER_STOP_GRACE`].
fn stop_in_background_with<F>(child: Child, pids: LivePids, grace: Duration, done: F)
where
    F: FnOnce() + Send + 'static,
{
    // `Builder::spawn` drops its closure on failure, and the child with it.
    // The job therefore sits in a shared slot, so the fallback below can take
    // it back.
    let slot = Arc::new(Mutex::new(Some(StopJob { child, pids, done })));
    let worker_slot = Arc::clone(&slot);
    let spawned = std::thread::Builder::new()
        .name("kabelsalat-browser-stop".to_string())
        .spawn(move || {
            let job = worker_slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(mut job) = job {
                stop_and_forget(&mut job.child, &job.pids, grace);
                (job.done)();
            }
        });
    if let Err(err) = spawned {
        eprintln!("kabelsalat: could not start the browser stop thread ({err}); killing it now");
        let job = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(job) = job {
            stop_without_thread(job.child, &job.pids, job.done);
        }
    }
}

/// The fallback when no stop worker can be spawned: [`terminate_child`] with a
/// zero grace — `SIGTERM` the group, then at once `SIGKILL` it and reap the
/// child (a blocking `wait`, but only on a child already killed) — then drop
/// the pid and call `done`. Waits out no grace, so it is fit for the GTK
/// thread.
fn stop_without_thread<F: FnOnce()>(mut child: Child, pids: &LivePids, done: F) {
    stop_and_forget(&mut child, pids, Duration::ZERO);
    done();
}

/// Terminate and reap `child` within `grace`, then drop its pid from `pids`:
/// in that order, so the pid leaves the registry only once reaped.
fn stop_and_forget(child: &mut Child, pids: &LivePids, grace: Duration) {
    let pid = child.id();
    terminate_child(child, grace);
    pids.remove(pid);
}

/// A browser whose leader has already exited: reap it and `SIGKILL` what is
/// left of its process group (`terminate_child` with a zero grace, which does
/// not block), then drop the pid from `pids`.
pub fn reap_dead(mut child: Child, pids: &LivePids) {
    let pid = child.id();
    terminate_child(&mut child, Duration::ZERO);
    pids.remove(pid);
}

/// The never-blocking stop for `Drop`: `SIGKILL` the group, `try_wait` once,
/// drop the pid from `pids`. Deletes nothing.
///
/// The pid is removed even when `try_wait` returns `Ok(None)` (the kill has
/// not landed yet): the child is then left an unreaped zombie of ours, which
/// keeps the pid from being reused, so the registry has nothing to guard.
///
/// The group gets `killpg` only (`kill_group_remnants`), never a bare
/// `kill(pid)`: a poll may have reaped the child already, and its pid may
/// since belong to someone else. The child itself gets `Child::kill`, which
/// does nothing once std has reaped it.
pub fn kill_now(child: &mut Child, pids: &LivePids) {
    let pid = child.id();
    #[cfg(unix)]
    kill_group_remnants(pid as libc::pid_t);
    let _ = child.kill();
    let _ = child.try_wait();
    pids.remove(pid);
}

/// App exit, the one place that blocks: `SIGTERM` `children` and wait for them
/// against one shared deadline ([`terminate_children`]), then wait until
/// `pids` is empty or that same deadline has passed — which covers children a
/// stop worker still holds — and `SIGKILL` the groups left in it.
pub fn stop_all_at_exit(mut children: Vec<Child>, pids: &LivePids, grace: Duration) {
    let deadline = Instant::now() + grace;
    let ids: Vec<u32> = children.iter().map(Child::id).collect();
    {
        let mut refs: Vec<&mut Child> = children.iter_mut().collect();
        terminate_children(&mut refs, grace);
    }
    for id in ids {
        pids.remove(id);
    }
    while !pids.is_empty() && Instant::now() < deadline {
        std::thread::sleep(TERM_POLL);
    }
    // A registered pid may already be reaped — a worker reaps inside
    // `terminate_child` and only then removes it, and this is a snapshot — so
    // the bare pid may have been recycled. Its process *group* cannot: every
    // registered pid led its own group, and a group id stays allocated while
    // any member lives. Hence `killpg` only, never a bare `kill`.
    #[cfg(unix)]
    for pid in pids.snapshot() {
        if let Ok(pid) = libc::pid_t::try_from(pid) {
            kill_group_remnants(pid);
        }
    }
}

/// End the Chromiums a previous app instance left running on `profiles`.
///
/// Each entry is a profile directory and the paths that count as its
/// `--user-data-dir`. The owner named by `<profile>/SingletonLock` is ended if
/// [`crate::browsers::lock_owner`] says it is ours: `SIGTERM` to every owner's
/// process group, one shared `grace` for them to go, then `SIGKILL` to every
/// owner's process group, alive or not, since an owner that exited on
/// `SIGTERM` can leave helpers behind. Blocks up to `grace`; call it off the
/// GTK thread.
pub fn reap_orphans(profiles: &[(PathBuf, Vec<PathBuf>)], grace: Duration) {
    #[cfg(unix)]
    {
        let Some(hostname) = hostname() else {
            eprintln!("kabelsalat: no hostname; not looking for orphaned browsers");
            return;
        };
        reap_orphans_in(profiles, &hostname, Path::new("/proc"), grace);
    }
    #[cfg(not(unix))]
    let _ = (profiles, grace);
}

/// The [`reap_orphans`] input for the start-up `scan` of `state_dir`, trash
/// aside. Per browser directory with a `profile/`: that profile, with itself
/// and, for a migrated browser, `browsers/<migrated_from>` (the path a
/// Chromium started before the migration still names) as the
/// `--user-data-dir`s that count. Per migrated browser without `profile/`
/// whose `browsers/<migrated_from>` is still in the scan (its migration
/// rename is owed): that old directory, with itself as the only path. Pure.
pub fn orphan_candidates(state_dir: &Path, scan: &Scan) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let live = scan
        .browsers
        .iter()
        .filter(|entry| !entry.name.starts_with(TRASH_PREFIX));
    let mut out = Vec::new();
    for entry in live {
        let old = match &entry.meta {
            MetaRead::Ok(meta) => valid_old_name(meta.migrated_from.as_deref()),
            MetaRead::Missing | MetaRead::Unreadable(_) => None,
        };
        let old_path = old.map(|old| state_dir.join(OLD_ROOT).join(old));
        if entry.children.iter().any(|c| c == PROFILE_CHILD) {
            let profile = profile_path(&browser_dir(state_dir, &entry.name));
            let mut paths = vec![profile.clone()];
            paths.extend(old_path);
            out.push((profile, paths));
        } else if let (Some(old), Some(path)) = (old, old_path)
            && scan.old.iter().any(|name| name == old)
        {
            // Migration still owes this browser its profile: a Chromium
            // started before it holds `browsers/<old>`, and the rename must
            // not move the profile out from under it.
            out.push((path.clone(), vec![path]));
        }
    }
    out
}

/// The name of a browser directory's profile child, as [`profile_path`]
/// spells it.
const PROFILE_CHILD: &str = "profile";

/// This machine's hostname, as Chromium writes it into `SingletonLock`.
#[cfg(unix)]
fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `gethostname` writes at most `buf.len()` bytes into `buf`.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8(buf[..end].to_vec()).ok()
}

/// [`reap_orphans`] over a given `hostname` and `/proc`, for tests.
#[cfg(unix)]
fn reap_orphans_in(
    profiles: &[(PathBuf, Vec<PathBuf>)],
    hostname: &str,
    proc_root: &Path,
    grace: Duration,
) {
    let mut owners: Vec<u32> = Vec::new();
    for (dir, paths) in profiles {
        let Ok(target) = std::fs::read_link(dir.join("SingletonLock")) else {
            continue;
        };
        let Some(target) = target.to_str() else {
            continue;
        };
        let paths: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        if let Some(pid) = crate::browsers::lock_owner(target, hostname, proc_root, &paths)
            && !owners.contains(&pid)
        {
            owners.push(pid);
        }
    }
    // Never ourselves, nor anything a pid_t cannot name.
    let own = std::process::id();
    let owners: Vec<libc::pid_t> = owners
        .into_iter()
        .filter(|pid| *pid != own)
        .filter_map(|pid| libc::pid_t::try_from(pid).ok())
        .filter(|pid| *pid > 1)
        .collect();
    if owners.is_empty() {
        return;
    }
    // `lock_owner` checked each pid's argv just now. These are not our
    // children (their parent died), so a zombie is reaped by whoever adopted
    // them and counts as gone.
    for pid in &owners {
        signal_group(*pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + grace;
    let alive = |pid: &libc::pid_t| proc_alive(proc_root, *pid as u32);
    while owners.iter().any(alive) && Instant::now() < deadline {
        std::thread::sleep(TERM_POLL);
    }
    // Every owner's group, alive or not: an owner that exited on SIGTERM can
    // leave helpers behind. `killpg` only — an exited owner's pid may have
    // been recycled, its group id not while a member lives.
    for pid in &owners {
        kill_group_remnants(*pid);
    }
}

/// Whether `<proc_root>/<pid>` is a running process: missing, unreadable, a
/// zombie (`Z`) or dead (`X`) all count as not alive.
#[cfg(unix)]
fn proc_alive(proc_root: &Path, pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")) else {
        return false;
    };
    // `pid (comm) state ...`: comm may hold spaces and parentheses, so the
    // state follows the *last* `)`.
    match stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.trim_start().chars().next())
    {
        Some('Z' | 'X') | None => false,
        Some(_) => true,
    }
}

/// What [`remove_dir_in_background`] did with a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    /// Moved aside; a worker deletes it (or, without a thread, the next
    /// start's sweep).
    Started,
    /// There was nothing at that path.
    Missing,
    /// It could not be moved aside and stays where it is, undeleted.
    Failed(String),
}

/// Get the browser directory `dir` out of the way now and delete it on a
/// worker thread; says whether it was moved aside.
///
/// The rename is a cheap directory operation, so the main thread never walks
/// the profile's thousands of files. It is also the *only* thing that makes
/// background deletion safe: once renamed, the worker owns a path nobody else
/// can ever ask for again.
///
/// If the directory cannot be moved aside, nothing is deleted here
/// ([`Removal::Failed`]). Deleting it under its original name would race a
/// browser that re-occupies exactly that path (the caller has already
/// released the group's browser slot, so an immediate re-spawn is legal).
/// Leaving it costs a directory that stays on disk — strictly better than
/// deleting a live profile underneath a running Chromium; the caller tells
/// the user where that matters.
pub fn remove_dir_in_background(dir: &Path) -> Removal {
    let target = match move_aside(dir) {
        Ok(Some(target)) => target,
        Ok(None) => return Removal::Missing,
        Err(err) => {
            eprintln!(
                "kabelsalat: could not move browser directory {} aside ({err}); \
                 leaving it in place",
                dir.display()
            );
            return Removal::Failed(err.to_string());
        }
    };
    let spawned = std::thread::Builder::new()
        .name("kabelsalat-profile-rm".to_string())
        .spawn(move || {
            if let Err(err) = remove_profile(&target) {
                eprintln!(
                    "kabelsalat: could not remove browser directory {}: {err}",
                    target.display()
                );
            }
        });
    if spawned.is_err() {
        // Out of threads: the trash is the start-up sweep's next time.
        eprintln!("kabelsalat: could not start the browser directory removal thread");
    }
    Removal::Started
}

/// Rename `profile` to a sibling trash name so it can be deleted safely in the
/// background. `None` means the profile is still sitting at its original path
/// and MUST NOT be deleted.
///
/// A profile that does not exist at all is nothing to move and nothing to
/// delete, so that is `None` too.
pub fn move_profile_aside(profile: &Path) -> Option<PathBuf> {
    match move_aside(profile) {
        Ok(moved) => moved,
        Err(err) => {
            eprintln!(
                "kabelsalat: could not move browser profile {} aside ({err}); \
                 leaving it in place",
                profile.display()
            );
            None
        }
    }
}

/// Rename `path` to its [`trash_path`]: `Ok(Some(trash))`, `Ok(None)` when
/// there is nothing at `path`, an error when it stays where it is.
fn move_aside(path: &Path) -> std::io::Result<Option<PathBuf>> {
    let trash = trash_path(path).ok_or_else(|| std::io::Error::other("no file name"))?;
    match std::fs::rename(path, &trash) {
        Ok(()) => Ok(Some(trash)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Sibling path a profile is renamed to before background deletion. `None` for
/// a path with no file name. Pure — the counter only keeps names unique.
pub fn trash_path(profile: &Path) -> Option<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = profile.file_name()?.to_string_lossy().into_owned();
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let parent = profile.parent().unwrap_or(Path::new("."));
    Some(parent.join(format!(
        "{TRASH_PREFIX}{name}-{}-{unique}",
        std::process::id()
    )))
}

/// Remove a profile directory. A missing directory is success.
pub fn remove_profile(profile: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(profile) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// `create_dir_all` with mode 0700 for every directory it creates: a
/// browser's profile holds its cookies.
fn create_profile_dir(profile: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(profile)
}

/// Start the existing browser `uuid`: `spawn` gets its `profile/`, after
/// what [`start_step`] decides: a `profile.old` without `profile/` is
/// renamed back first, else a migration rename still owed runs first. If
/// that rename fails, [`BrowserError::Restore`] or
/// [`BrowserError::Migration`] is returned without spawning, and nothing is
/// deleted, so neither the set-aside profile nor the old one is cut off by a
/// fresh one. A failed spawn keeps the directory.
pub fn spawn_existing<T>(
    state_dir: &Path,
    uuid: &str,
    spawn: impl FnOnce(&Path) -> Result<T, BrowserError>,
) -> Result<T, BrowserError> {
    spawn_existing_by(state_dir, uuid, spawn, |from, to| std::fs::rename(from, to))
}

/// [`spawn_existing`] with the rename of the first step injected, so a test
/// can make it fail whoever runs it.
fn spawn_existing_by<T>(
    state_dir: &Path,
    uuid: &str,
    spawn: impl FnOnce(&Path) -> Result<T, BrowserError>,
    rename: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<T, BrowserError> {
    let dir = browser_dir(state_dir, uuid);
    let profile = profile_path(&dir);
    let meta = read_meta(&dir);
    let migrated_from = match &meta {
        MetaRead::Ok(meta) => valid_old_name(meta.migrated_from.as_deref()),
        MetaRead::Missing | MetaRead::Unreadable(_) => None,
    };
    let present = |path: &Path| std::fs::symlink_metadata(path).is_ok();
    let facts = StartFacts {
        profile: present(&profile),
        profile_old: present(&profile_old_path(&dir)),
        old_dir: migrated_from.is_some_and(|old| present(&state_dir.join(OLD_ROOT).join(old))),
    };
    match start_step(migrated_from, facts) {
        StartStep::Spawn => {}
        StartStep::RestoreOld => {
            rename(&profile_old_path(&dir), &profile)
                .map_err(|err| BrowserError::Restore(dir.clone(), err))?;
        }
        StartStep::RenameFirst { old } => {
            let old = state_dir.join(OLD_ROOT).join(&old);
            rename(&old, &profile).map_err(|error| BrowserError::Migration {
                old,
                target: profile.clone(),
                error,
            })?;
        }
    }
    spawn(&profile)
}

/// Move the old profile `browsers/<old>` into browser `browser_uuid` as its
/// `profile/`: the one rename of the migration, at start-up
/// ([`run_migration`]). [`spawn_existing`] makes the same rename when a start
/// finds it still owed.
pub fn migrate_profile(state_dir: &Path, old: &str, browser_uuid: &str) -> std::io::Result<()> {
    std::fs::rename(
        state_dir.join(OLD_ROOT).join(old),
        profile_path(&browser_dir(state_dir, browser_uuid)),
    )
}

/// Execute the migration `steps` (as `browsers::plan_migration` orders them)
/// below `state_dir`: every `CreateMeta`, then `write_links` exactly once with
/// the `(group uuid, browser uuid)` links, then — only if it returns `true` —
/// every `Rename`. Returns the problems to report, one line each.
///
/// `write_links` persists the links in one `state.json` write and returns
/// whether it landed; if it did not, the caller keeps the links out of its
/// model, nothing is renamed, and the next start re-plans (the metas are
/// reused). A failure to save is the caller's to report, not listed here.
/// A meta that cannot be written drops its link and rename; a rename that
/// fails leaves the old directory for the next start. Nothing is deleted.
pub fn run_migration(
    state_dir: &Path,
    steps: &[MigrationStep],
    write_links: impl FnOnce(&[(String, String)]) -> bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut failed: Vec<&str> = Vec::new();
    for step in steps {
        match step {
            MigrationStep::CreateMeta(meta) => {
                if let Err(err) = write_meta(&browser_dir(state_dir, &meta.uuid), meta) {
                    problems.push(format!("browser {}: {err}", meta.uuid));
                    failed.push(&meta.uuid);
                }
            }
            MigrationStep::Link { .. } | MigrationStep::Rename { .. } => {}
        }
    }
    let links: Vec<(String, String)> = steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::Link {
                group_uuid,
                browser_uuid,
            } => (!failed.contains(&browser_uuid.as_str()))
                .then(|| (group_uuid.clone(), browser_uuid.clone())),
            MigrationStep::CreateMeta(_) | MigrationStep::Rename { .. } => None,
        })
        .collect();
    if !write_links(&links) {
        return problems;
    }
    for step in steps {
        match step {
            MigrationStep::Rename { old, browser_uuid } => {
                if failed.contains(&browser_uuid.as_str()) {
                    continue;
                }
                if let Err(err) = migrate_profile(state_dir, old, browser_uuid) {
                    problems.push(crate::browsers::migration_failure_text(
                        &state_dir.join(OLD_ROOT).join(old),
                        &profile_path(&browser_dir(state_dir, browser_uuid)),
                        &err.to_string(),
                    ));
                }
            }
            MigrationStep::CreateMeta(_) | MigrationStep::Link { .. } => {}
        }
    }
    problems
}

/// Execute the start-up sweep `steps` below `state_dir`. Problems go to
/// stderr; nothing is returned, because nothing waits on the sweep but the
/// spawns, and they may go ahead either way.
///
/// Defence in depth, since this deletes trees: a step whose path is not a
/// plain relative path below `state_dir` (absolute, `..`, `.`) is refused,
/// and so is a `RemoveTree` whose last component is neither a `.trash-*`
/// name nor a [`crate::browsers::Leftover`] directly inside a browser
/// directory. A `<target>.old` is removed only while an entry named
/// `<target>` exists next to it when the step runs; whether that entry is a
/// complete copy is not checked here. It is not a fresh profile Chromium made
/// beside a set-aside one, because a start renames a lone `profile.old` back
/// first and does not start if that fails ([`crate::browsers::start_step`]),
/// and a save or reset does the same for its target before copying. A
/// `Rename` must be `<target>.old` -> `<target>` within one browser
/// directory, onto a missing target. A copy's `.tmp` or `.old`, removed or
/// renamed, is touched only while the browser directory's `meta.json`,
/// re-read here, loads, is not `Unknown` and names that directory's uuid. A `.meta.json.tmp` (the
/// `write_meta` temp file) is removed without a meta check, also in a
/// directory with no `meta.json`: `write_meta` renames it onto `meta.json`
/// once it is complete, so one found by the start-up scan is a write that
/// never finished, nothing reads it, and the `meta.json` beside it (if any)
/// is intact; removing it loses no state. A `RemoveEphemeral` must name a
/// browser directory whose `meta.json`, re-read here, says `Ephemeral` and
/// names that directory's uuid. Removals never follow a
/// symlink: a link or a file is removed itself. A `RemoveEmptyDir` is
/// `rmdir`, silent when the directory is not empty or gone.
pub fn run_sweep(state_dir: &Path, steps: &[SweepStep]) {
    for step in steps {
        match step {
            SweepStep::RemoveTree(rel) => {
                let is_trash = rel
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| name.starts_with(TRASH_PREFIX));
                if !below_state_dir(rel) || !(is_trash || removable_leftover(state_dir, rel)) {
                    eprintln!("kabelsalat: sweep refused to remove {}", rel.display());
                    continue;
                }
                if let Err(err) = remove_entry(&state_dir.join(rel))
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    eprintln!(
                        "kabelsalat: sweep could not remove {}: {err}",
                        rel.display()
                    );
                }
            }
            SweepStep::RemoveEmptyDir(rel) => {
                if !below_state_dir(rel) {
                    eprintln!("kabelsalat: sweep refused to remove {}", rel.display());
                    continue;
                }
                match std::fs::remove_dir(state_dir.join(rel)) {
                    Ok(()) => {}
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                        ) => {}
                    Err(err) => {
                        eprintln!(
                            "kabelsalat: sweep could not remove {}: {err}",
                            rel.display()
                        )
                    }
                }
            }
            SweepStep::Rename { from, to } => {
                let allowed = below_state_dir(from)
                    && below_state_dir(to)
                    && old_back_to_target(from, to)
                    && to
                        .parent()
                        .is_some_and(|dir| copy_leftovers_allowed(&state_dir.join(dir)));
                if !allowed {
                    eprintln!(
                        "kabelsalat: sweep refused to rename {} to {}",
                        from.display(),
                        to.display()
                    );
                    continue;
                }
                // rename(2) would silently replace an empty target directory.
                if std::fs::symlink_metadata(state_dir.join(to)).is_ok() {
                    eprintln!(
                        "kabelsalat: sweep refused to rename onto existing {}",
                        to.display()
                    );
                    continue;
                }
                if let Err(err) = std::fs::rename(state_dir.join(from), state_dir.join(to)) {
                    eprintln!(
                        "kabelsalat: sweep could not rename {} to {}: {err}",
                        from.display(),
                        to.display()
                    );
                }
            }
            SweepStep::RemoveEphemeral(rel) => {
                let name = browser_dir_name(rel);
                let ephemeral = name.is_some()
                    && below_state_dir(rel)
                    && match read_meta(&state_dir.join(rel)) {
                        MetaRead::Ok(meta) => {
                            name == Some(meta.uuid.as_str())
                                && meta.persistence
                                    == Some(crate::browsers::PersistenceMeta::Ephemeral)
                        }
                        MetaRead::Missing | MetaRead::Unreadable(_) => false,
                    };
                if !ephemeral {
                    eprintln!("kabelsalat: sweep refused to remove {}", rel.display());
                    continue;
                }
                if let Err(err) = remove_entry(&state_dir.join(rel))
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    eprintln!(
                        "kabelsalat: sweep could not remove {}: {err}",
                        rel.display()
                    );
                }
            }
        }
    }
}

/// `Some(name)` if `rel` is `<ROOT>/<name>`, a non-trash browser directory.
fn browser_dir_name(rel: &Path) -> Option<&str> {
    let mut parts = rel.components().map(|c| c.as_os_str().to_str());
    let (Some(Some(root)), Some(Some(name)), None) = (parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    (root == crate::browsers::ROOT && !name.starts_with(TRASH_PREFIX)).then_some(name)
}

/// `(browser dir, name)` if `rel` is `<ROOT>/<browser>/<name>`.
fn in_browser_dir(rel: &Path) -> Option<(&Path, &str)> {
    let name = rel.file_name()?.to_str()?;
    let dir = rel.parent()?;
    browser_dir_name(dir)?;
    Some((dir, name))
}

/// Whether `rel` is a copy or meta leftover directly inside a browser
/// directory that may go: the `write_meta` temp file always; a copy's `.tmp`,
/// and its `<target>.old` while `<target>` exists next to it, only if the
/// browser's meta is known ([`copy_leftovers_allowed`]).
fn removable_leftover(state_dir: &Path, rel: &Path) -> bool {
    let Some((dir, name)) = in_browser_dir(rel) else {
        return false;
    };
    match crate::browsers::leftover(name) {
        Some(crate::browsers::Leftover::MetaTemp) => true,
        Some(crate::browsers::Leftover::CopyTemp) => copy_leftovers_allowed(&state_dir.join(dir)),
        Some(crate::browsers::Leftover::Old { target }) => {
            std::fs::symlink_metadata(state_dir.join(dir).join(target)).is_ok()
                && copy_leftovers_allowed(&state_dir.join(dir))
        }
        None => false,
    }
}

/// Whether the sweep may touch the copy leftovers of the browser directory
/// `dir`: its `meta.json`, re-read here, names `dir`'s own uuid and is of a
/// kind this binary knows. A missing, unreadable or `Unknown` meta (a newer
/// binary's browser), or one naming another uuid, gets no step at all.
fn copy_leftovers_allowed(dir: &Path) -> bool {
    use crate::browsers::PersistenceMeta;
    match read_meta(dir) {
        MetaRead::Ok(meta) if dir.file_name() != Some(std::ffi::OsStr::new(&meta.uuid)) => false,
        MetaRead::Ok(meta) => match meta.persistence {
            None | Some(PersistenceMeta::Persistent { .. }) | Some(PersistenceMeta::Ephemeral) => {
                true
            }
            Some(PersistenceMeta::Unknown) => false,
        },
        MetaRead::Missing | MetaRead::Unreadable(_) => false,
    }
}

/// Whether `from` -> `to` is `<target>.old` -> `<target>` inside one browser
/// directory.
fn old_back_to_target(from: &Path, to: &Path) -> bool {
    let (Some((from_dir, from_name)), Some((to_dir, to_name))) =
        (in_browser_dir(from), in_browser_dir(to))
    else {
        return false;
    };
    from_dir == to_dir
        && match crate::browsers::leftover(from_name) {
            Some(crate::browsers::Leftover::Old { target }) => target == to_name,
            Some(crate::browsers::Leftover::MetaTemp)
            | Some(crate::browsers::Leftover::CopyTemp)
            | None => false,
        }
}

/// Whether `rel` is a non-empty relative path of plain names only.
fn below_state_dir(rel: &Path) -> bool {
    rel.components().next().is_some()
        && rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// Remove `path`: a real directory with its tree, anything else (a file, a
/// symlink) itself, never what a symlink points to.
fn remove_entry(path: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path)?.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Defined in the pure module, where the lifecycle model holds it.
pub use crate::browsers::CdpEndpoint;

/// Parse the two-line `DevToolsActivePort` file Chromium writes with
/// `--remote-debugging-port=0`: the chosen port, then the browser websocket
/// path. The second line carries no trailing newline.
pub fn parse_devtools_active_port(contents: &str) -> Option<CdpEndpoint> {
    let mut lines = contents.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    if port == 0 {
        return None;
    }
    let browser_ws_path = lines.next()?.trim();
    if browser_ws_path.is_empty() {
        return None;
    }
    Some(CdpEndpoint {
        port,
        browser_ws_path: browser_ws_path.to_string(),
    })
}

/// `<profile>/DevToolsActivePort` — pure path derivation.
pub fn devtools_port_path(profile: &Path) -> PathBuf {
    profile.join("DevToolsActivePort")
}

/// Give a freshly created profile the state Chromium would otherwise ask the user
/// for on its first run.
///
/// `--no-first-run` suppresses the welcome flow for the run it is passed to, but
/// Chromium still treats a user-data-dir without the `First Run` sentinel as new and
/// keeps offering the setup prompts. Writing the sentinel plus a small `Preferences`
/// file settles it once, at the only moment it is safe to: a directory this process
/// just created, before Chromium has ever opened it.
///
/// The seeded values are deliberately few — the defaults a browser embedded in a
/// terminal wants, not a general opinion about how the user should browse.
fn seed_profile(profile: &Path) -> std::io::Result<()> {
    std::fs::write(profile.join(FIRST_RUN_SENTINEL), b"")?;
    let default = profile.join(DEFAULT_PROFILE_SUBDIR);
    std::fs::create_dir_all(&default)?;
    std::fs::write(default.join(PREFERENCES_FILE), DEFAULT_PREFERENCES)
}

/// Resolve the Chromium binary against `PATH`, preferring the candidate
/// `pinned` ([`resolve_pinned_in`]).
fn resolve_pinned(pinned: Option<&str>) -> Option<(String, PathBuf)> {
    let path = std::env::var_os("PATH")?;
    resolve_pinned_in(pinned, &path)
}

/// The lookup behind [`resolve_pinned_in`]: the first of `candidates`
/// present as an executable file in one of the `path_var` entries wins.
/// Candidate order beats PATH order. Pure but for reading file metadata.
pub fn resolve_binary_in(candidates: &[&str], path_var: &OsStr) -> Option<PathBuf> {
    for candidate in candidates {
        for dir in std::env::split_paths(path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let full = dir.join(candidate);
            if is_executable_file(&full) {
                return Some(full);
            }
        }
    }
    None
}

/// The Chromium to run for a browser pinned to candidate `pinned`: that
/// candidate if it is on `path`, otherwise the first of [`BROWSER_CANDIDATES`]
/// that is. Returns the candidate *name* used with its full path, so the
/// caller can pin it. A pinned name that is no candidate counts as absent.
///
/// A browser's cookies are encrypted with a key that belongs to one binary's
/// keyring entry, so a copied profile only logs in again under the same one.
pub fn resolve_pinned_in(pinned: Option<&str>, path: &OsStr) -> Option<(String, PathBuf)> {
    let found = |name: &str| resolve_binary_in(&[name], path).map(|p| (name.to_string(), p));
    pinned
        .and_then(|name| BROWSER_CANDIDATES.iter().find(|c| **c == name))
        .and_then(|name| found(name))
        .or_else(|| BROWSER_CANDIDATES.iter().find_map(|name| found(name)))
}

/// The remote-debugging flag: `None` lets Chromium pick a free port.
fn debugging_port_arg(port: Option<u16>) -> String {
    format!("--remote-debugging-port={}", port.unwrap_or(0))
}

/// Total time the app may spend on exit: stopping the browsers and removing
/// the directories owed removal. What is left is the next start's sweep.
pub const EXIT_BUDGET: Duration = Duration::from_secs(5);

/// One browser removal owed at exit: its directory, and the old directory
/// still owed its migration rename (`browsers::owed_old_dir`, already joined
/// to the state directory), which goes with it as in `Effect::RemoveDir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitRemoval {
    pub dir: PathBuf,
    pub owed_old: Option<PathBuf>,
}

/// Rename every directory in `dirs` to a `.trash-*` sibling and return the
/// trash paths. A directory that cannot be moved is left alone and not
/// returned: it is never deleted under its own name. An owed old directory
/// follows its browser directory once that is moved aside or was not there,
/// and stays with it when it cannot be moved (as `Effect::RemoveDir`).
fn rename_all_to_trash(dirs: &[ExitRemoval]) -> Vec<PathBuf> {
    let mut trash = Vec::new();
    for removal in dirs {
        match move_aside(&removal.dir) {
            Ok(moved) => {
                trash.extend(moved);
                trash.extend(removal.owed_old.as_deref().and_then(move_profile_aside));
            }
            Err(err) => eprintln!(
                "kabelsalat: could not move browser directory {} aside ({err}); \
                 leaving it in place",
                removal.dir.display()
            ),
        }
    }
    trash
}

/// Remove `dirs` within `deadline`: first rename them all to trash (cheap),
/// then delete the trash on worker threads, waiting for them until `deadline`.
/// What the deadline cuts off stays as `.trash-*` for the next start's sweep.
pub fn remove_all_at_exit(dirs: Vec<ExitRemoval>, deadline: Instant) {
    remove_all_by(&dirs, deadline, |trash| {
        if let Err(err) = remove_profile(trash) {
            eprintln!("kabelsalat: could not remove {}: {err}", trash.display());
        }
    });
}

/// [`remove_all_at_exit`] with the deletion of one trash path injected, so a
/// test can watch what is on disk when deleting starts, or make it slow.
fn remove_all_by<F>(dirs: &[ExitRemoval], deadline: Instant, remove: F)
where
    F: Fn(&Path) + Send + Sync + 'static,
{
    remove_trash_by(rename_all_to_trash(dirs), deadline, remove);
}

/// The delete-and-wait half of [`remove_all_at_exit`], with the deletion
/// injected so a test can make it slow.
fn remove_trash_by<F>(trash: Vec<PathBuf>, deadline: Instant, remove: F)
where
    F: Fn(&Path) + Send + Sync + 'static,
{
    let remove = Arc::new(remove);
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let mut pending = 0usize;
    for path in trash {
        let remove = Arc::clone(&remove);
        let done = done.clone();
        let spawned = std::thread::Builder::new()
            .name("kabelsalat-exit-rm".to_string())
            .spawn(move || {
                remove(&path);
                let _ = done.send(());
            });
        match spawned {
            Ok(_) => pending += 1,
            // Out of threads: do not delete here and block the exit; the
            // trash is the next start's sweep.
            Err(err) => eprintln!("kabelsalat: no thread to remove browser trash: {err}"),
        }
    }
    drop(done);
    while pending > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if finished.recv_timeout(left).is_err() {
            return;
        }
        pending -= 1;
    }
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        match std::fs::metadata(path) {
            Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browsers::{BrowserMeta, ROOT};
    use std::ffi::OsString;

    /// A grace for tests: never the 3 s production constant.
    const TEST_GRACE: Duration = Duration::from_millis(300);
    /// A grace a well-behaved child never sits out, for tests that assert
    /// it was not: [`FAR_BELOW_LONG_GRACE`] leaves a loaded machine seconds.
    const LONG_GRACE: Duration = Duration::from_secs(5);
    const FAR_BELOW_LONG_GRACE: Duration = Duration::from_secs(2);

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kabelsalat-browser-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn touch_exec(path: &Path) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(path, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    const UUID_A: &str = "11111111-1111-4111-8111-111111111111";
    const UUID_B: &str = "22222222-2222-4222-8222-222222222222";

    #[test]
    fn devtools_port_file_parses_without_trailing_newline() {
        // Chromium writes no trailing newline after the second line.
        let parsed = parse_devtools_active_port("40455\n/devtools/browser/66dad126-b59e").unwrap();
        assert_eq!(parsed.port, 40455);
        assert_eq!(parsed.browser_ws_path, "/devtools/browser/66dad126-b59e");
        assert_eq!(parsed.url(), "http://127.0.0.1:40455");
    }

    #[test]
    fn devtools_port_file_parses_with_trailing_newline() {
        let parsed = parse_devtools_active_port("40455\n/devtools/browser/abc\n").unwrap();
        assert_eq!(parsed.port, 40455);
        assert_eq!(parsed.browser_ws_path, "/devtools/browser/abc");
    }

    #[test]
    fn devtools_port_file_rejects_bad_input() {
        // Empty, port-only, non-numeric, port 0, above u16, leading blank line:
        // all mean "no endpoint", never a panic or a garbage endpoint.
        assert!(parse_devtools_active_port("").is_none());
        assert!(parse_devtools_active_port("40455").is_none());
        assert!(parse_devtools_active_port("40455\n").is_none());
        assert!(parse_devtools_active_port("no-port\n/devtools/browser/abc").is_none());
        assert!(parse_devtools_active_port("0\n/devtools/browser/abc").is_none());
        assert!(parse_devtools_active_port("70000\n/devtools/browser/abc").is_none());
        assert!(parse_devtools_active_port("\n40455\n/devtools/browser/abc").is_none());
    }

    #[test]
    fn devtools_port_path_is_inside_the_profile() {
        let path = devtools_port_path(Path::new("/s/browsers/uuid-a"));
        assert_eq!(path, PathBuf::from("/s/browsers/uuid-a/DevToolsActivePort"));
    }

    #[test]
    fn resolve_binary_finds_nothing_in_empty_path() {
        assert_eq!(
            resolve_binary_in(BROWSER_CANDIDATES, &OsString::from("")),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_binary_prefers_candidate_order_over_path_order() {
        let dir = tmp_dir("resolve");
        let first = dir.join("a");
        let second = dir.join("b");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        // "google-chrome" comes earlier on PATH, but "chromium" wins by order.
        touch_exec(&first.join("google-chrome"));
        touch_exec(&second.join("chromium"));
        let path = std::env::join_paths([&first, &second]).unwrap();
        assert_eq!(
            resolve_binary_in(BROWSER_CANDIDATES, &path),
            Some(second.join("chromium"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_binary_ignores_non_executable_files() {
        let dir = tmp_dir("nonexec");
        std::fs::write(dir.join("chromium"), b"not executable").unwrap();
        let path = std::env::join_paths([&dir]).unwrap();
        assert_eq!(resolve_binary_in(BROWSER_CANDIDATES, &path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_binary_falls_through_to_last_candidate() {
        let dir = tmp_dir("fallthrough");
        touch_exec(&dir.join("google-chrome"));
        let path = std::env::join_paths([&dir]).unwrap();
        assert_eq!(
            resolve_binary_in(BROWSER_CANDIDATES, &path),
            Some(dir.join("google-chrome"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_url_accepts_only_browsable_urls() {
        use DefaultUrlError::*;
        let cases: &[(&str, Result<Option<String>, DefaultUrlError>)] = &[
            // Cleared: an empty (or blank) setting is a valid "no default URL".
            ("", Ok(None)),
            ("   ", Ok(None)),
            ("\t\n ", Ok(None)),
            // The case this whole helper exists for: a flag, not a URL.
            ("--disable-web-security", Err(LooksLikeFlag)),
            ("-", Err(LooksLikeFlag)),
            ("  --headless", Err(LooksLikeFlag)),
            // Whitespace inside would become a second Chromium argument.
            ("hello world", Err(NotAUrl)),
            ("http://example.org /etc/passwd", Err(NotAUrl)),
            // Supported schemes, scheme lowercased, the rest kept as typed.
            (
                "http://example.org/a?b=1#c",
                Ok(Some("http://example.org/a?b=1#c".into())),
            ),
            (
                "HTTPS://Example.ORG/Path",
                Ok(Some("https://Example.ORG/Path".into())),
            ),
            ("FiLe:///tmp/x.html", Ok(Some("file:///tmp/x.html".into()))),
            // A bare host gains the implied scheme, address-bar style.
            ("localhost:3000", Ok(Some("http://localhost:3000".into()))),
            (
                "example.org/path",
                Ok(Some("http://example.org/path".into())),
            ),
            // Anything else is not a page this pane opens.
            ("ftp://host/file", Err(UnsupportedScheme("ftp".into()))),
            (
                "JavaScript://alert(1)",
                Err(UnsupportedScheme("javascript".into())),
            ),
            // Both sides of the per-scheme rule: http needs a host, file needs
            // a path (and has no host at all, by construction).
            ("http://", Err(NotAUrl)),
            ("https:///just/a/path", Err(NotAUrl)),
            ("file://", Err(NotAUrl)),
            ("file:///", Ok(Some("file:///".into()))),
            (
                "file:///home/c/notes.html",
                Ok(Some("file:///home/c/notes.html".into())),
            ),
            // Surrounding whitespace is trimmed, not rejected.
            (
                "  https://example.org  ",
                Ok(Some("https://example.org".into())),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(&normalize_default_url(input), expected, "input: {input:?}");
        }
    }

    #[test]
    fn default_url_errors_all_say_something() {
        for err in [
            DefaultUrlError::LooksLikeFlag,
            DefaultUrlError::UnsupportedScheme("ftp".into()),
            DefaultUrlError::NotAUrl,
        ] {
            assert!(!err.to_string().is_empty(), "{err:?}");
        }
    }

    #[test]
    fn trash_path_is_a_sibling_that_the_sweep_takes_for_trash() {
        let dir = browser_dir(Path::new("/s"), UUID_A);
        let trash = trash_path(&dir).unwrap();
        assert_eq!(trash.parent(), dir.parent());
        let name = trash.file_name().unwrap().to_str().unwrap().to_string();
        assert!(name.starts_with(TRASH_PREFIX), "{name}");
    }

    #[test]
    fn trash_paths_are_unique() {
        let profile = browser_dir(Path::new("/s"), UUID_A);
        assert_ne!(trash_path(&profile), trash_path(&profile));
        assert_eq!(trash_path(Path::new("/")), None);
    }

    // sdlint: proves BrowserDirectory "a directory is removed by a rename to trash first and a delete on a worker thread; a persistent browser whose directory could not be moved aside is reported with its path"
    #[test]
    fn background_removal_frees_the_path_immediately() {
        let dir = tmp_dir("bg-remove");
        let profile = browser_dir(&dir, UUID_A);
        std::fs::create_dir_all(profile.join("Default")).unwrap();
        std::fs::write(profile.join("Default").join("Cookies"), b"x").unwrap();
        assert_eq!(remove_dir_in_background(&profile), Removal::Started);
        // The rename happens synchronously, so the group's path is free at once.
        assert!(!profile.exists());
        // And the trash is emptied shortly after, by the worker.
        for _ in 0..200 {
            let empty = std::fs::read_dir(dir.join(ROOT))
                .map(|mut e| e.next().is_none())
                .unwrap_or(false);
            if empty {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            std::fs::read_dir(dir.join(ROOT)).unwrap().next().is_none(),
            "background worker did not empty the trash"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves ProcessLayer "a stop sends SIGTERM to Chromium's process group, waits up to 3 s for the leader, then SIGKILLs the group"
    #[cfg(unix)]
    #[test]
    fn terminate_child_ends_a_well_behaved_child_gracefully() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        terminate_child(&mut child, LONG_GRACE);
        // SIGTERM was enough, so we did not sit out the whole grace period.
        assert!(
            start.elapsed() < FAR_BELOW_LONG_GRACE,
            "{:?}",
            start.elapsed()
        );
        // Reaped: a second wait cannot block on a live process.
        assert!(child.try_wait().is_ok());
    }

    // sdlint: proves ProcessLayer "a stop sends SIGTERM to Chromium's process group, waits up to 3 s for the leader, then SIGKILLs the group"
    #[cfg(unix)]
    #[test]
    fn terminate_child_escalates_when_sigterm_is_ignored() {
        let mut child = Command::new("sh")
            .arg("-c")
            // A self-contained busy loop: a `sleep` would be `exec`ed by some
            // shells (losing the trap), and waiting on a child makes others
            // exit on SIGTERM despite it. It is SIGKILLed a moment later.
            // "ready" is printed once the trap is installed, so the signal
            // cannot race the shell's startup.
            .arg("trap '' TERM; echo ready; while :; do :; done")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        {
            use std::io::Read as _;
            let mut out = child.stdout.take().unwrap();
            let mut buf = [0u8; 6];
            out.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"ready\n");
        }
        let grace = Duration::from_millis(120);
        let start = Instant::now();
        terminate_child(&mut child, grace);
        let elapsed = start.elapsed();
        assert!(elapsed >= grace, "escalated too early: {elapsed:?}");
        assert!(elapsed < grace + Duration::from_secs(5), "{elapsed:?}");
        assert!(child.try_wait().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn terminate_child_on_an_already_dead_child_is_a_no_op() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _ = child.wait();
        let start = Instant::now();
        terminate_child(&mut child, TEST_GRACE);
        terminate_child(&mut child, TEST_GRACE); // idempotent
        assert!(start.elapsed() < TEST_GRACE);
    }

    #[test]
    fn background_removal_of_a_missing_profile_does_nothing() {
        let dir = tmp_dir("bg-missing");
        std::fs::create_dir_all(dir.join(ROOT)).unwrap();
        let profile = browser_dir(&dir, UUID_A);
        assert_eq!(move_profile_aside(&profile), None);
        assert_eq!(remove_dir_in_background(&profile), Removal::Missing);
        assert!(
            std::fs::read_dir(dir.join(ROOT)).unwrap().next().is_none(),
            "a missing profile must not create trash"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves BrowserDirectory "a directory is removed by a rename to trash first and a delete on a worker thread; a persistent browser whose directory could not be moved aside is reported with its path"
    #[cfg(unix)]
    #[test]
    fn a_profile_that_cannot_be_moved_aside_is_never_deleted() {
        use std::os::unix::fs::PermissionsExt as _;
        // SAFETY: `geteuid` is a pure read of the calling process's identity.
        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores the directory permissions this relies on
        }
        let dir = tmp_dir("bg-rename-fails");
        let root = dir.join(ROOT);
        let profile = browser_dir(&dir, UUID_A);
        std::fs::create_dir_all(profile.join("Default")).unwrap();
        std::fs::write(profile.join("Default").join("Cookies"), b"x").unwrap();
        // Read-only parent: the rename out of the way cannot succeed.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o500)).unwrap();

        assert_eq!(move_profile_aside(&profile), None);
        assert!(
            matches!(remove_dir_in_background(&profile), Removal::Failed(_)),
            "a directory left in place must be reported"
        );
        // Give any (wrongly) spawned worker a chance to do damage.
        std::thread::sleep(Duration::from_millis(50));

        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            profile.join("Default").join("Cookies").exists(),
            "a profile that could not be moved aside was deleted under its live name"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn terminate_children_shares_one_deadline_across_all_children() {
        let mut children: Vec<Child> = (0..4)
            .map(|_| {
                let mut child = Command::new("sh")
                    .arg("-c")
                    .arg("trap '' TERM; echo ready; while :; do :; done")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                {
                    use std::io::Read as _;
                    let mut out = child.stdout.take().unwrap();
                    let mut buf = [0u8; 6];
                    out.read_exact(&mut buf).unwrap();
                    assert_eq!(&buf, b"ready\n");
                }
                child
            })
            .collect();

        let grace = Duration::from_millis(300);
        let start = Instant::now();
        {
            let mut refs: Vec<&mut Child> = children.iter_mut().collect();
            terminate_children(&mut refs, grace);
        }
        let elapsed = start.elapsed();
        assert!(elapsed >= grace, "escalated too early: {elapsed:?}");
        // The whole point: one grace, not one per child. A grace per child
        // takes 4 × 300 ms; the bound leaves 600 ms for a loaded machine and
        // stays 300 ms below that.
        assert!(
            elapsed < grace * 3,
            "grace was paid per child: {elapsed:?} for 4 children"
        );
        for child in &mut children {
            assert!(child.try_wait().is_ok(), "child was not reaped");
        }
    }

    #[cfg(unix)]
    #[test]
    fn terminate_children_reaps_a_mix_of_live_and_dead_children() {
        let mut dead = Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut live = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        {
            let mut refs: Vec<&mut Child> = vec![&mut dead, &mut live];
            terminate_children(&mut refs, LONG_GRACE);
        }
        // Both were well behaved, so the shared grace was not sat out.
        assert!(
            start.elapsed() < FAR_BELOW_LONG_GRACE,
            "{:?}",
            start.elapsed()
        );
        assert!(matches!(dead.try_wait(), Ok(Some(_))));
        assert!(matches!(live.try_wait(), Ok(Some(_))));
    }

    #[cfg(unix)]
    #[test]
    fn terminate_children_on_an_empty_slice_is_a_no_op() {
        let start = Instant::now();
        terminate_children(&mut [], TEST_GRACE);
        assert!(start.elapsed() < TEST_GRACE);
    }

    /// Spawn `sh -c script` into its own process group, exactly the way
    /// [`Browser::spawn`] launches Chromium, and read the single line the
    /// script prints (the grandchild's pid).
    #[cfg(unix)]
    fn spawn_group_leader_printing_pid(script: &str) -> (Child, libc::pid_t) {
        use std::io::Read as _;
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        isolate_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        let mut out = child.stdout.take().unwrap();
        let mut line = String::new();
        let mut byte = [0u8; 1];
        loop {
            let read = out.read(&mut byte).unwrap();
            if read == 0 || byte[0] == b'\n' {
                break;
            }
            line.push(byte[0] as char);
        }
        let pid: libc::pid_t = line.trim().parse().unwrap();
        (child, pid)
    }

    /// Is `pid` still a signallable process?
    #[cfg(unix)]
    fn alive(pid: libc::pid_t) -> bool {
        // SAFETY: `kill` with signal 0 only probes; it changes nothing.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[cfg(unix)]
    fn wait_until_gone(pid: libc::pid_t) -> bool {
        for _ in 0..400 {
            if !alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        !alive(pid)
    }

    #[cfg(unix)]
    #[test]
    fn a_child_is_spawned_into_its_own_process_group() {
        let (mut child, _) = spawn_group_leader_printing_pid("echo $$; sleep 30");
        let pid = child.id() as libc::pid_t;
        // SAFETY: a pure read of our own live child's process group id.
        let pgid = unsafe { libc::getpgid(pid) };
        assert_eq!(pgid, pid, "child is not its own process group leader");
        // SAFETY: same read for ourselves.
        let ours = unsafe { libc::getpgid(0) };
        assert_ne!(pgid, ours, "child shares our process group");
        terminate_child(&mut child, TEST_GRACE);
    }

    #[cfg(unix)]
    #[test]
    fn terminating_a_group_leader_takes_its_grandchildren_with_it() {
        // A shell that forks a long sleeper (the stand-in for Chromium's
        // zygote/GPU/renderer processes) and then exits *gracefully* on
        // SIGTERM — the case where signalling the direct pid alone leaks.
        let (mut child, grandchild) =
            spawn_group_leader_printing_pid("sleep 300 & echo $!; trap 'exit 0' TERM; wait");
        assert!(alive(grandchild), "the sleeper never started");

        terminate_child(&mut child, TEST_GRACE);

        assert!(matches!(child.try_wait(), Err(_) | Ok(Some(_))));
        assert!(
            wait_until_gone(grandchild),
            "grandchild {grandchild} survived termination"
        );
    }

    #[cfg(unix)]
    #[test]
    fn terminate_children_takes_grandchildren_with_it_too() {
        let mut spawned: Vec<(Child, libc::pid_t)> = (0..3)
            .map(|_| {
                spawn_group_leader_printing_pid("sleep 300 & echo $!; trap 'exit 0' TERM; wait")
            })
            .collect();
        let grandchildren: Vec<libc::pid_t> = spawned.iter().map(|(_, pid)| *pid).collect();
        for pid in &grandchildren {
            assert!(alive(*pid));
        }
        {
            let mut refs: Vec<&mut Child> = spawned.iter_mut().map(|(c, _)| c).collect();
            terminate_children(&mut refs, TEST_GRACE);
        }
        for pid in &grandchildren {
            assert!(wait_until_gone(*pid), "grandchild {pid} survived shutdown");
        }
    }

    /// A child reaped behind `Child`'s back: every later `try_wait` fails with
    /// `ECHILD`, which is the only way this error is reachable in practice.
    #[cfg(unix)]
    fn externally_reaped_child() -> Child {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        let mut status: libc::c_int = 0;
        // SAFETY: a blocking `waitpid` on our own child, deliberately reaping
        // it out from under `Child` to make `try_wait` fail afterwards.
        unsafe {
            libc::waitpid(pid, &mut status, 0);
        }
        assert!(child.try_wait().is_err(), "try_wait did not start failing");
        child
    }

    #[cfg(unix)]
    #[test]
    fn a_child_whose_try_wait_errors_does_not_consume_the_shared_grace() {
        let mut broken = externally_reaped_child();
        let grace = Duration::from_millis(400);
        let start = Instant::now();
        {
            let mut refs: Vec<&mut Child> = vec![&mut broken];
            terminate_children(&mut refs, grace);
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < grace,
            "an unwaitable child sat out the whole grace: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn one_unwaitable_child_does_not_delay_its_well_behaved_siblings() {
        let mut broken = externally_reaped_child();
        let mut good = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let grace = Duration::from_millis(400);
        let start = Instant::now();
        {
            let mut refs: Vec<&mut Child> = vec![&mut broken, &mut good];
            terminate_children(&mut refs, grace);
        }
        let elapsed = start.elapsed();
        assert!(elapsed < grace, "grace was sat out: {elapsed:?}");
        assert!(matches!(good.try_wait(), Ok(Some(_))), "sibling not reaped");
    }

    #[test]
    fn remove_profile_is_idempotent() {
        let dir = tmp_dir("remove");
        let profile = browser_dir(&dir, UUID_B);
        std::fs::create_dir_all(&profile).unwrap();
        remove_profile(&profile).unwrap();
        remove_profile(&profile).unwrap(); // missing dir is success
        assert!(!profile.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A child in its own process group (as Chromium is spawned) running
    /// `script`; returns once it printed "ready", so traps are installed.
    #[cfg(unix)]
    fn spawn_ready(script: &str, args: &[&str]) -> Child {
        spawn_ready_with(script, args, true)
    }

    /// [`spawn_ready`], but left in our own process group when `isolate` is
    /// false: its pid then names no process group, so only a bare `kill`
    /// reaches it.
    #[cfg(unix)]
    fn spawn_ready_with(script: &str, args: &[&str], isolate: bool) -> Child {
        use std::io::Read as _;
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(script)
            .arg("sh")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if isolate {
            isolate_process_group(&mut command);
        }
        let mut child = command.spawn().unwrap();
        let mut out = child.stdout.take().unwrap();
        let mut buf = [0u8; 6];
        out.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ready\n");
        child
    }

    /// Ignores SIGTERM; only SIGKILL ends it.
    const STUBBORN: &str = "trap '' TERM; echo ready; while :; do :; done";
    /// Exits on SIGTERM.
    const POLITE: &str = "trap 'exit 0' TERM; echo ready; while :; do :; done";

    /// Gone, or a zombie: independent of the code under test.
    #[cfg(unix)]
    fn dead_in_proc(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => matches!(
                stat.rsplit_once(')')
                    .and_then(|(_, rest)| rest.trim_start().chars().next()),
                Some('Z' | 'X')
            ),
        }
    }

    #[cfg(unix)]
    fn wait_dead(pid: u32) -> bool {
        for _ in 0..400 {
            if dead_in_proc(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        dead_in_proc(pid)
    }

    /// A `done` callback that reports on a channel.
    fn done_channel() -> (
        impl FnOnce() + Send + 'static,
        std::sync::mpsc::Receiver<()>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            move || {
                let _ = tx.send(());
            },
            rx,
        )
    }

    // sdlint: proves ProcessLayer "a pid leaves the registry only after its child was reaped, so a pid in it cannot have been reused"
    #[test]
    fn live_pids_insert_remove_snapshot() {
        let pids = LivePids::default();
        assert!(pids.is_empty());
        pids.insert(7);
        pids.clone().insert(9); // clones share the set
        let mut snap = pids.snapshot();
        snap.sort_unstable();
        assert_eq!(snap, vec![7, 9]);
        assert!(!pids.is_empty());
        pids.remove(7);
        pids.remove(9);
        assert!(pids.is_empty());
    }

    #[test]
    fn live_pids_survive_a_poisoned_lock() {
        let pids = LivePids::default();
        let inner = pids.clone();
        let _ = std::thread::spawn(move || {
            let _guard = inner.0.lock().unwrap();
            panic!("poison the lock");
        })
        .join();
        assert!(pids.0.is_poisoned());
        pids.insert(3);
        assert_eq!(pids.snapshot(), vec![3]);
    }

    // sdlint: proves ProcessLayer "a pid leaves the registry only after its child was reaped, so a pid in it cannot have been reused"
    // sdlint: proves ProcessLayer "a stop the user or a prune asks for runs on a worker thread; if no thread can be spawned the group is killed and reaped at once, never waited for"
    #[cfg(unix)]
    #[test]
    fn stop_in_background_reaps_a_well_behaved_child_and_calls_done() {
        let child = spawn_ready(POLITE, &[]);
        let pid = child.id();
        let pids = LivePids::default();
        pids.insert(pid);
        let (done, rx) = done_channel();
        let start = Instant::now();
        stop_in_background_with(child, pids.clone(), LONG_GRACE, done);
        // The caller is not blocked by the stop (a stubborn child shows it
        // with a long grace: `stop_all_at_exit_ends_a_stubborn_child_held_by_a_stop_worker`).
        assert!(
            start.elapsed() < FAR_BELOW_LONG_GRACE,
            "{:?}",
            start.elapsed()
        );
        rx.recv_timeout(LONG_GRACE).expect("done not called");
        assert!(
            start.elapsed() < FAR_BELOW_LONG_GRACE,
            "grace was sat out: {:?}",
            start.elapsed()
        );
        assert!(dead_in_proc(pid), "child still alive");
        assert!(pids.is_empty(), "pid left in the registry");
    }

    #[cfg(unix)]
    #[test]
    fn stop_in_background_escalates_when_sigterm_is_ignored() {
        let child = spawn_ready(STUBBORN, &[]);
        let pid = child.id();
        let pids = LivePids::default();
        pids.insert(pid);
        let (done, rx) = done_channel();
        let grace = Duration::from_millis(150);
        let start = Instant::now();
        stop_in_background_with(child, pids.clone(), grace, done);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("done not called");
        assert!(start.elapsed() >= grace, "escalated too early");
        assert!(dead_in_proc(pid), "child survived the escalation");
        assert!(pids.is_empty());
    }

    // sdlint: proves ProcessLayer "a stop the user or a prune asks for runs on a worker thread; if no thread can be spawned the group is killed and reaped at once, never waited for"
    #[cfg(unix)]
    #[test]
    fn stop_without_thread_kills_reaps_and_calls_done_at_once() {
        let child = spawn_ready(STUBBORN, &[]);
        let pid = child.id();
        let pids = LivePids::default();
        pids.insert(pid);
        let mut called = false;
        let start = Instant::now();
        stop_without_thread(child, &pids, || called = true);
        // No grace is waited out: the stubborn child would have held it.
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert!(called, "done not called");
        assert!(pids.is_empty(), "pid left in the registry");
        // Reaped, not merely killed: no zombie is left.
        assert!(!Path::new(&format!("/proc/{pid}")).exists(), "not reaped");
    }

    // sdlint: proves ProcessLayer "a Browser dropped without being taken apart kills its group without waiting, deletes nothing and says so on stderr"
    #[cfg(unix)]
    #[test]
    fn kill_now_does_not_wait_on_a_stubborn_child_and_empties_the_registry() {
        let mut child = spawn_ready(STUBBORN, &[]);
        let pid = child.id();
        let pids = LivePids::default();
        pids.insert(pid);
        let start = Instant::now();
        kill_now(&mut child, &pids);
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(pids.is_empty());
        assert!(wait_dead(pid), "child survived kill_now");
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn reap_dead_takes_the_grandchildren_of_an_exited_child() {
        let (child, grandchild) = spawn_group_leader_printing_pid("sleep 300 & echo $!; exit 0");
        let pid = child.id();
        assert!(wait_dead(pid), "leader did not exit");
        assert!(
            !dead_in_proc(grandchild as u32),
            "the sleeper never started"
        );
        let pids = LivePids::default();
        pids.insert(pid);
        reap_dead(child, &pids);
        assert!(pids.is_empty());
        assert!(
            wait_dead(grandchild as u32),
            "grandchild {grandchild} survived"
        );
        // Reaped: the leader's /proc entry is gone, not a zombie.
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    #[cfg(unix)]
    #[test]
    fn stop_all_at_exit_shares_one_deadline_across_own_children() {
        let children: Vec<Child> = (0..3).map(|_| spawn_ready(STUBBORN, &[])).collect();
        let ids: Vec<u32> = children.iter().map(Child::id).collect();
        let pids = LivePids::default();
        for id in &ids {
            pids.insert(*id);
        }
        let grace = Duration::from_millis(400);
        let start = Instant::now();
        stop_all_at_exit(children, &pids, grace);
        let elapsed = start.elapsed();
        assert!(elapsed >= grace, "escalated too early: {elapsed:?}");
        // A grace per child takes 3 × 400 ms; the bound leaves 500 ms of
        // headroom and stays 300 ms below that.
        assert!(
            elapsed < Duration::from_millis(900),
            "grace paid more than once: {elapsed:?}"
        );
        assert!(pids.is_empty(), "own children left in the registry");
        for id in ids {
            assert!(
                !Path::new(&format!("/proc/{id}")).exists(),
                "{id} not reaped"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn stop_all_at_exit_ends_a_stubborn_child_held_by_a_stop_worker() {
        let child = spawn_ready(STUBBORN, &[]);
        let pid = child.id();
        let pids = LivePids::default();
        pids.insert(pid);
        let (done, rx) = done_channel();
        // A worker that would otherwise wait for a long time.
        let handed = Instant::now();
        stop_in_background_with(child, pids.clone(), Duration::from_secs(30), done);
        // Handing a stubborn child to a stop worker does not block.
        assert!(
            handed.elapsed() < Duration::from_secs(2),
            "{:?}",
            handed.elapsed()
        );
        let grace = Duration::from_millis(300);
        let start = Instant::now();
        stop_all_at_exit(Vec::new(), &pids, grace);
        let elapsed = start.elapsed();
        // The wait for the worker ran: the child was not killed at once.
        assert!(elapsed >= grace, "did not wait for the worker: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        rx.recv_timeout(Duration::from_secs(3))
            .expect("worker never saw its child die");
        assert!(dead_in_proc(pid));
        assert!(pids.is_empty());
    }

    // sdlint: proves ShutdownPath "the exit stops every process with one shared deadline, also those a stop worker holds, and removes only the directories of ephemeral and doomed browsers, renamed to trash before any delete, each with the old directory it still owes its migration"
    #[cfg(unix)]
    #[test]
    fn stop_all_at_exit_shares_one_deadline_between_own_and_worker_held_children() {
        let own = spawn_ready(STUBBORN, &[]);
        let own_pid = own.id();
        let held = spawn_ready(STUBBORN, &[]);
        let held_pid = held.id();
        let pids = LivePids::default();
        pids.insert(own_pid);
        pids.insert(held_pid);
        let (done, rx) = done_channel();
        stop_in_background_with(held, pids.clone(), Duration::from_secs(30), done);
        let grace = Duration::from_millis(500);
        let start = Instant::now();
        stop_all_at_exit(vec![own], &pids, grace);
        let elapsed = start.elapsed();
        assert!(elapsed >= grace, "escalated too early: {elapsed:?}");
        // A grace of its own for the worker-held phase takes 2 × 500 ms; the
        // bound leaves 250 ms of headroom and stays 250 ms below that.
        assert!(
            elapsed < Duration::from_millis(750),
            "the worker-held phase got a grace of its own: {elapsed:?}"
        );
        rx.recv_timeout(Duration::from_secs(3))
            .expect("worker never saw its child die");
        assert!(dead_in_proc(own_pid) && dead_in_proc(held_pid));
        assert!(pids.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn stop_all_at_exit_never_signals_a_bare_registered_pid() {
        // A registered pid that names no process group stands for a pid a
        // worker reaped (and the kernel may have recycled) but has not yet
        // removed: only `killpg` may be used on registry entries.
        let mut bare = spawn_ready_with(STUBBORN, &[], false);
        let pid = bare.id();
        let pids = LivePids::default();
        pids.insert(pid);
        stop_all_at_exit(Vec::new(), &pids, Duration::from_millis(50));
        std::thread::sleep(Duration::from_millis(100));
        let survived = matches!(bare.try_wait(), Ok(None));
        let _ = bare.kill();
        let _ = bare.wait();
        assert!(survived, "a bare pid from the registry was SIGKILLed");
    }

    #[test]
    fn stop_all_at_exit_with_an_empty_registry_returns_at_once() {
        let start = Instant::now();
        stop_all_at_exit(Vec::new(), &LivePids::default(), Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    /// A profile directory whose `SingletonLock` names `host-pid`.
    #[cfg(unix)]
    fn locked_profile(dir: &Path, name: &str, host: &str, pid: u32) -> PathBuf {
        let profile = dir.join(name);
        std::fs::create_dir_all(&profile).unwrap();
        std::os::unix::fs::symlink(format!("{host}-{pid}"), profile.join("SingletonLock")).unwrap();
        profile
    }

    // sdlint: proves ProcessLayer "an orphan counts only when its lock names this host and its command line names one of the browser's profile paths; orphans are ended at start-up within one shared grace"
    #[cfg(unix)]
    #[test]
    fn reap_orphans_ends_the_owner_of_a_profile() {
        let dir = tmp_dir("orphan-ends");
        let profile = dir.join("a");
        let arg = format!("--user-data-dir={}", profile.display());
        let mut orphan = spawn_ready(POLITE, &[&arg]);
        let pid = orphan.id();
        locked_profile(&dir, "a", "testhost", pid);
        reap_orphans_in(
            &[(profile.clone(), vec![profile.clone()])],
            "testhost",
            Path::new("/proc"),
            Duration::from_secs(5),
        );
        assert!(dead_in_proc(pid), "orphan survived");
        let _ = orphan.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn reap_orphans_escalates_on_a_stubborn_owner() {
        let dir = tmp_dir("orphan-stubborn");
        let profile = dir.join("a");
        let arg = format!("--user-data-dir={}", profile.display());
        let mut orphan = spawn_ready(STUBBORN, &[&arg]);
        let pid = orphan.id();
        locked_profile(&dir, "a", "testhost", pid);
        let grace = Duration::from_millis(150);
        let start = Instant::now();
        reap_orphans_in(
            &[(profile.clone(), vec![profile.clone()])],
            "testhost",
            Path::new("/proc"),
            grace,
        );
        assert!(start.elapsed() >= grace, "escalated too early");
        assert!(wait_dead(pid), "stubborn orphan survived");
        let _ = orphan.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves ProcessLayer "an orphan counts only when its lock names this host and its command line names one of the browser's profile paths; orphans are ended at start-up within one shared grace"
    #[cfg(unix)]
    #[test]
    fn reap_orphans_leaves_a_process_with_another_profile_alone() {
        let dir = tmp_dir("orphan-other");
        let a = dir.join("a");
        let b = dir.join("b");
        let other_arg = format!("--user-data-dir={}", dir.join("elsewhere").display());
        let mut bystander = spawn_ready(POLITE, &[&other_arg]);
        let a_arg = format!("--user-data-dir={}", a.display());
        let mut orphan = spawn_ready(POLITE, &[&a_arg]);
        // `b`'s lock names the bystander, whose argv names another profile.
        locked_profile(&dir, "a", "testhost", orphan.id());
        locked_profile(&dir, "b", "testhost", bystander.id());
        reap_orphans_in(
            &[(a.clone(), vec![a.clone()]), (b.clone(), vec![b.clone()])],
            "testhost",
            Path::new("/proc"),
            Duration::from_secs(5),
        );
        assert!(dead_in_proc(orphan.id()), "the real owner survived");
        // The bystander dies on SIGTERM; give a wrongly sent one time to land.
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            matches!(bystander.try_wait(), Ok(None)),
            "a process with another profile was signalled"
        );
        terminate_child(&mut bystander, TEST_GRACE);
        let _ = orphan.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn reap_orphans_kills_helpers_left_in_the_group_of_an_owner_that_exited() {
        let dir = tmp_dir("orphan-helpers");
        let profile = dir.join("a");
        let pidfile = dir.join("helper.pid");
        std::fs::create_dir_all(&dir).unwrap();
        let arg = format!("--user-data-dir={}", profile.display());
        // The helper inherits the ignored SIGTERM; the leader then exits on it.
        let mut orphan = spawn_ready(
            "trap '' TERM; sleep 300 & echo $! > \"$2\"; trap 'exit 0' TERM; echo ready; while :; do :; done",
            &[&arg, pidfile.to_str().unwrap()],
        );
        let helper: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(!dead_in_proc(helper), "the helper never started");
        locked_profile(&dir, "a", "testhost", orphan.id());
        reap_orphans_in(
            &[(profile.clone(), vec![profile.clone()])],
            "testhost",
            Path::new("/proc"),
            Duration::from_secs(5),
        );
        let gone = wait_dead(helper);
        if !gone {
            // SAFETY: test cleanup of the helper we just confirmed alive.
            unsafe { libc::kill(helper as libc::pid_t, libc::SIGKILL) };
        }
        let _ = orphan.wait();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(gone, "helper {helper} survived its exited owner");
    }

    #[cfg(unix)]
    #[test]
    fn reap_orphans_never_sigkills_a_bare_pid() {
        // An owner outside a process group of its own: the escalation is
        // `killpg` only, so it cannot reach a recycled pid either.
        let dir = tmp_dir("orphan-bare");
        let profile = dir.join("a");
        let arg = format!("--user-data-dir={}", profile.display());
        let mut owner = spawn_ready_with(STUBBORN, &[&arg], false);
        locked_profile(&dir, "a", "testhost", owner.id());
        reap_orphans_in(
            &[(profile.clone(), vec![profile.clone()])],
            "testhost",
            Path::new("/proc"),
            Duration::from_millis(50),
        );
        std::thread::sleep(Duration::from_millis(100));
        let survived = matches!(owner.try_wait(), Ok(None));
        let _ = owner.kill();
        let _ = owner.wait();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(survived, "a bare pid was SIGKILLed");
    }

    #[cfg(unix)]
    #[test]
    fn proc_alive_reads_the_process_state() {
        let mut child = spawn_ready(POLITE, &[]);
        let pid = child.id();
        assert!(proc_alive(Path::new("/proc"), pid));
        terminate_child(&mut child, TEST_GRACE);
        assert!(!proc_alive(Path::new("/proc"), pid));
        let dir = tmp_dir("proc-zombie");
        std::fs::create_dir_all(dir.join("42")).unwrap();
        std::fs::write(dir.join("42").join("stat"), "42 (a b) c) Z 1 42").unwrap();
        assert!(!proc_alive(&dir, 42), "a zombie is not alive");
        std::fs::write(dir.join("42").join("stat"), "42 (a b) c) R 1 42").unwrap();
        assert!(proc_alive(&dir, 42));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- phase 2: browser directories ------------------------------------

    fn bmeta(uuid: &str, from: Option<&str>) -> BrowserMeta {
        BrowserMeta {
            uuid: uuid.to_string(),
            name: "n".to_string(),
            origin_group: None,
            migrated_from: from.map(str::to_string),
            binary: None,
            persistence: None,
        }
    }

    /// `dir/rel` with a file `f` inside, so it is not empty.
    fn full_dir(dir: &Path, rel: &str) -> PathBuf {
        let path = dir.join(rel);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("f"), b"x").unwrap();
        path
    }

    #[test]
    fn run_sweep_removes_trash_and_empty_dirs_and_leaves_a_full_old_root() {
        let dir = tmp_dir("run-sweep");
        let trash = full_dir(&dir, &format!("{ROOT}/.trash-a-1-0/baseline"));
        let old_trash = full_dir(&dir, &format!("{OLD_ROOT}/.trash-b-1-0"));
        let kept = full_dir(&dir, &format!("{OLD_ROOT}/g"));
        let empty = dir.join(ROOT).join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        run_sweep(
            &dir,
            &[
                SweepStep::RemoveTree(PathBuf::from(ROOT).join(".trash-a-1-0")),
                SweepStep::RemoveTree(PathBuf::from(OLD_ROOT).join(".trash-b-1-0")),
                SweepStep::RemoveEmptyDir(PathBuf::from(ROOT).join("empty")),
                SweepStep::RemoveEmptyDir(PathBuf::from(OLD_ROOT)),
            ],
        );
        assert!(!trash.parent().unwrap().exists(), "trash kept");
        assert!(!old_trash.exists(), "old-root trash kept");
        assert!(!empty.exists(), "empty browser directory kept");
        assert!(kept.join("f").exists(), "a non-empty old root lost content");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_sweep_refuses_a_tree_outside_the_state_dir() {
        let dir = tmp_dir("run-sweep-outside");
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let outside = full_dir(&dir, ".trash-outside");
        run_sweep(
            &state,
            &[
                SweepStep::RemoveTree(outside.clone()),
                SweepStep::RemoveTree(PathBuf::from("..").join(".trash-outside")),
                SweepStep::RemoveEmptyDir(PathBuf::from("..")),
            ],
        );
        assert!(
            outside.join("f").exists(),
            "a tree outside the state dir was removed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_sweep_refuses_a_tree_that_is_not_trash() {
        let dir = tmp_dir("run-sweep-not-trash");
        let browser = full_dir(&dir, &format!("{ROOT}/u/profile"));
        run_sweep(
            &dir,
            &[
                SweepStep::RemoveTree(PathBuf::from(ROOT).join("u")),
                SweepStep::RemoveTree(PathBuf::from(ROOT)),
            ],
        );
        assert!(browser.join("f").exists(), "a non-trash tree was removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_sweep_removes_a_trash_symlink_without_following_it() {
        let dir = tmp_dir("run-sweep-symlink");
        let target = full_dir(&dir, "elsewhere");
        std::fs::create_dir_all(dir.join(ROOT)).unwrap();
        let link = dir.join(ROOT).join(".trash-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        run_sweep(
            &dir,
            &[SweepStep::RemoveTree(
                PathBuf::from(ROOT).join(".trash-link"),
            )],
        );
        assert!(std::fs::symlink_metadata(&link).is_err(), "symlink kept");
        assert!(target.join("f").exists(), "the symlink was followed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_sweep_removes_a_trash_file() {
        let dir = tmp_dir("run-sweep-file");
        std::fs::create_dir_all(dir.join(OLD_ROOT)).unwrap();
        let file = dir.join(OLD_ROOT).join(".trash-file");
        std::fs::write(&file, b"x").unwrap();
        run_sweep(
            &dir,
            &[SweepStep::RemoveTree(
                PathBuf::from(OLD_ROOT).join(".trash-file"),
            )],
        );
        assert!(!file.exists(), "trash file kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- phase 3: copy leftovers and ephemeral browsers -------------------

    fn in_browser(uuid: &str, name: &str) -> PathBuf {
        PathBuf::from(ROOT).join(uuid).join(name)
    }

    #[test]
    fn run_sweep_removes_copy_leftovers() {
        let dir = tmp_dir("run-sweep-leftovers");
        write_meta(&browser_dir(&dir, "u"), &bmeta("u", None)).unwrap();
        let tmp = full_dir(&dir, &format!("{ROOT}/u/baseline.tmp"));
        let meta_tmp = dir.join(ROOT).join("u").join(".meta.json.tmp");
        std::fs::write(&meta_tmp, b"{").unwrap();
        let old = full_dir(&dir, &format!("{ROOT}/u/profile.old"));
        let profile = full_dir(&dir, &format!("{ROOT}/u/profile"));
        // A meta temp file goes even where there is no meta.json.
        std::fs::create_dir_all(dir.join(ROOT).join("m")).unwrap();
        let lone_meta_tmp = dir.join(ROOT).join("m").join(".meta.json.tmp");
        std::fs::write(&lone_meta_tmp, b"{").unwrap();
        run_sweep(
            &dir,
            &[
                SweepStep::RemoveTree(in_browser("u", "baseline.tmp")),
                SweepStep::RemoveTree(in_browser("u", ".meta.json.tmp")),
                SweepStep::RemoveTree(in_browser("u", "profile.old")),
                SweepStep::RemoveTree(in_browser("m", ".meta.json.tmp")),
            ],
        );
        assert!(!tmp.exists(), "baseline.tmp kept");
        assert!(!meta_tmp.exists(), ".meta.json.tmp kept");
        assert!(!lone_meta_tmp.exists(), "lone .meta.json.tmp kept");
        assert!(!old.exists(), "profile.old kept next to profile");
        assert!(profile.join("f").exists(), "profile lost");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_sweep_cleans_the_copy_leftovers_of_a_persistent_browser() {
        use crate::browsers::{Baseline, PersistenceMeta};
        let dir = tmp_dir("run-sweep-leftovers-persistent");
        // An interrupted save or reset: what phase 3 leaves, with a
        // `persistent` meta, with and without a baseline.
        for (uuid, baseline) in [("s", Baseline::Saved), ("n", Baseline::None)] {
            let mut meta = bmeta(uuid, None);
            meta.persistence = Some(PersistenceMeta::Persistent { baseline });
            write_meta(&browser_dir(&dir, uuid), &meta).unwrap();
            full_dir(&dir, &format!("{ROOT}/{uuid}/baseline.tmp"));
            full_dir(&dir, &format!("{ROOT}/{uuid}/profile.old"));
            full_dir(&dir, &format!("{ROOT}/{uuid}/profile"));
            full_dir(&dir, &format!("{ROOT}/{uuid}/baseline.old"));
            run_sweep(
                &dir,
                &[
                    SweepStep::RemoveTree(in_browser(uuid, "baseline.tmp")),
                    SweepStep::RemoveTree(in_browser(uuid, "profile.old")),
                    SweepStep::Rename {
                        from: in_browser(uuid, "baseline.old"),
                        to: in_browser(uuid, "baseline"),
                    },
                ],
            );
            let root = dir.join(ROOT).join(uuid);
            assert!(!root.join("baseline.tmp").exists(), "{uuid}: .tmp kept");
            assert!(!root.join("profile.old").exists(), "{uuid}: .old kept");
            assert!(root.join("profile/f").exists(), "{uuid}: profile lost");
            assert!(
                root.join("baseline/f").exists(),
                "{uuid}: baseline.old not renamed back"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_sweep_leaves_the_copy_leftovers_of_a_browser_whose_meta_names_another_uuid() {
        let dir = tmp_dir("run-sweep-leftovers-other-uuid");
        write_meta(&browser_dir(&dir, "b1"), &bmeta("someone-else", None)).unwrap();
        full_dir(&dir, &format!("{ROOT}/b1/baseline.tmp"));
        full_dir(&dir, &format!("{ROOT}/b1/profile"));
        full_dir(&dir, &format!("{ROOT}/b1/profile.old"));
        full_dir(&dir, &format!("{ROOT}/b1/baseline.old"));
        run_sweep(
            &dir,
            &[
                SweepStep::RemoveTree(in_browser("b1", "baseline.tmp")),
                SweepStep::RemoveTree(in_browser("b1", "profile.old")),
                SweepStep::Rename {
                    from: in_browser("b1", "baseline.old"),
                    to: in_browser("b1", "baseline"),
                },
            ],
        );
        let root = dir.join(ROOT).join("b1");
        assert!(root.join("baseline.tmp/f").exists(), ".tmp removed");
        assert!(root.join("profile.old/f").exists(), ".old removed");
        assert!(root.join("baseline.old/f").exists(), ".old renamed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_sweep_refuses_an_old_target_without_its_target_and_other_names() {
        let dir = tmp_dir("run-sweep-old-alone");
        write_meta(&browser_dir(&dir, "u"), &bmeta("u", None)).unwrap();
        let old = full_dir(&dir, &format!("{ROOT}/u/baseline.old"));
        let profile = full_dir(&dir, &format!("{ROOT}/u/profile"));
        let nested = full_dir(&dir, &format!("{ROOT}/u/profile/baseline.tmp"));
        let outside = full_dir(&dir, "elsewhere/u/profile.tmp");
        run_sweep(
            &dir,
            &[
                SweepStep::RemoveTree(in_browser("u", "baseline.old")),
                SweepStep::RemoveTree(in_browser("u", "profile")),
                SweepStep::RemoveTree(in_browser("u", "profile").join("baseline.tmp")),
                SweepStep::RemoveTree(PathBuf::from("elsewhere/u/profile.tmp")),
            ],
        );
        assert!(old.join("f").exists(), "the only baseline was removed");
        assert!(profile.join("f").exists(), "a profile was removed");
        assert!(
            nested.join("f").exists(),
            "a tree inside a profile was removed"
        );
        assert!(
            outside.join("f").exists(),
            "a leftover name outside the root was removed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_sweep_renames_an_old_target_back() {
        let dir = tmp_dir("run-sweep-rename");
        write_meta(&browser_dir(&dir, "u"), &bmeta("u", None)).unwrap();
        full_dir(&dir, &format!("{ROOT}/u/profile.old"));
        run_sweep(
            &dir,
            &[SweepStep::Rename {
                from: in_browser("u", "profile.old"),
                to: in_browser("u", "profile"),
            }],
        );
        let root = dir.join(ROOT).join("u");
        assert!(root.join("profile").join("f").exists(), "not renamed back");
        assert!(!root.join("profile.old").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_sweep_refuses_renames_it_did_not_plan() {
        let dir = tmp_dir("run-sweep-rename-refused");
        let root = dir.join(ROOT);
        for uuid in ["a", "b", "c", "d"] {
            write_meta(&browser_dir(&dir, uuid), &bmeta(uuid, None)).unwrap();
        }
        // Onto an existing (even empty) target: rename(2) would replace it.
        full_dir(&dir, &format!("{ROOT}/a/profile.old"));
        std::fs::create_dir_all(root.join("a").join("profile")).unwrap();
        // Across browser directories, and between unrelated names.
        full_dir(&dir, &format!("{ROOT}/b/profile.old"));
        full_dir(&dir, &format!("{ROOT}/c/baseline.old"));
        full_dir(&dir, &format!("{ROOT}/d/meta.json.old"));
        run_sweep(
            &dir,
            &[
                SweepStep::Rename {
                    from: in_browser("a", "profile.old"),
                    to: in_browser("a", "profile"),
                },
                SweepStep::Rename {
                    from: in_browser("b", "profile.old"),
                    to: in_browser("x", "profile"),
                },
                SweepStep::Rename {
                    from: in_browser("c", "baseline.old"),
                    to: in_browser("c", "profile"),
                },
                SweepStep::Rename {
                    from: in_browser("d", "meta.json.old"),
                    to: in_browser("d", "meta.json"),
                },
                SweepStep::Rename {
                    from: PathBuf::from("..").join("profile.old"),
                    to: PathBuf::from("..").join("profile"),
                },
            ],
        );
        assert!(root.join("a/profile.old/f").exists(), "replaced a target");
        assert!(
            root.join("b/profile.old/f").exists(),
            "moved across browsers"
        );
        assert!(!root.join("x").exists(), "moved across browsers");
        assert!(
            root.join("c/baseline.old/f").exists(),
            "renamed to another target"
        );
        assert!(
            root.join("d/meta.json.old/f").exists(),
            "renamed a non-copy name"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The meta.json texts of a browser `uuid` of each kind the sweep must
    /// leave alone, by label: unknown persistence, unreadable, missing.
    fn untouchable_metas() -> Vec<(&'static str, Option<String>)> {
        let base = r#""uuid":"p","name":"n","origin_group":null,"migrated_from":null"#;
        vec![
            (
                "unknown",
                Some(format!(r#"{{{base},"persistence":{{"kind":"later"}}}}"#)),
            ),
            ("unreadable", Some("{".to_string())),
            ("missing", None),
        ]
    }

    #[test]
    fn run_sweep_touches_no_copy_leftover_of_a_browser_with_an_unknown_or_unreadable_meta() {
        let dir = tmp_dir("run-sweep-untouchable");
        let mut steps = Vec::new();
        for (uuid, json) in untouchable_metas() {
            let browser = browser_with_meta(&dir, uuid, json.as_deref());
            for name in ["baseline.tmp", "profile.tmp", "profile.old", "baseline.old"] {
                full_dir(&browser, name);
            }
            steps.extend([
                SweepStep::RemoveTree(in_browser(uuid, "baseline.tmp")),
                SweepStep::RemoveTree(in_browser(uuid, "profile.tmp")),
                SweepStep::RemoveTree(in_browser(uuid, "profile.old")),
                SweepStep::Rename {
                    from: in_browser(uuid, "baseline.old"),
                    to: in_browser(uuid, "baseline"),
                },
            ]);
        }
        run_sweep(&dir, &steps);
        for (uuid, _) in untouchable_metas() {
            let browser = dir.join(ROOT).join(uuid);
            for name in ["baseline.tmp", "profile.tmp", "profile.old", "baseline.old"] {
                assert!(
                    browser.join(name).join("f").exists(),
                    "{uuid}: {name} touched"
                );
            }
            assert!(!browser.join("baseline").exists(), "{uuid}: renamed");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn browser_with_meta(dir: &Path, uuid: &str, meta: Option<&str>) -> PathBuf {
        let path = full_dir(dir, &format!("{ROOT}/{uuid}/profile"));
        let browser = path.parent().unwrap().to_path_buf();
        if let Some(json) = meta {
            std::fs::write(browser.join("meta.json"), json).unwrap();
        }
        browser
    }

    #[test]
    fn run_sweep_removes_an_ephemeral_browser() {
        let dir = tmp_dir("run-sweep-ephemeral");
        let mut meta = bmeta("e", None);
        meta.persistence = Some(crate::browsers::PersistenceMeta::Ephemeral);
        let browser = browser_with_meta(&dir, "e", None);
        write_meta(&browser, &meta).unwrap();
        run_sweep(
            &dir,
            &[SweepStep::RemoveEphemeral(PathBuf::from(ROOT).join("e"))],
        );
        assert!(!browser.exists(), "ephemeral browser kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves StartupMaintenance "an ephemeral directory is removed only after its executor re-read the meta and found it ephemeral and naming that directory"
    #[test]
    fn run_sweep_never_removes_a_browser_whose_meta_names_another_uuid() {
        let dir = tmp_dir("run-sweep-ephemeral-other-uuid");
        let mut meta = bmeta("someone-else", None);
        meta.persistence = Some(crate::browsers::PersistenceMeta::Ephemeral);
        let browser = browser_with_meta(&dir, "e", None);
        write_meta(&browser, &meta).unwrap();
        run_sweep(
            &dir,
            &[SweepStep::RemoveEphemeral(PathBuf::from(ROOT).join("e"))],
        );
        assert!(browser.join("profile/f").exists(), "browser removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves meta_is_the_browsers_truth
    // sdlint: proves no_automatic_deletion
    // sdlint: proves StartupMaintenance "an ephemeral directory is removed only after its executor re-read the meta and found it ephemeral and naming that directory"
    #[test]
    fn run_sweep_never_removes_a_browser_whose_meta_is_not_ephemeral() {
        let dir = tmp_dir("run-sweep-not-ephemeral");
        let base = r#""uuid":"p","name":"n","origin_group":null,"migrated_from":null"#;
        let cases = [
            (
                "persistent",
                Some(format!(
                    r#"{{{base},"persistence":{{"kind":"persistent"}}}}"#
                )),
            ),
            ("phase2", Some(format!("{{{base}}}"))),
            (
                "unknown",
                Some(format!(r#"{{{base},"persistence":{{"kind":"later"}}}}"#)),
            ),
            ("unreadable", Some("{".to_string())),
            ("missing", None),
        ];
        let mut steps = Vec::new();
        for (uuid, json) in &cases {
            browser_with_meta(&dir, uuid, json.as_deref());
            steps.push(SweepStep::RemoveEphemeral(PathBuf::from(ROOT).join(uuid)));
        }
        // Not a browser directory: the root itself, and a path inside one.
        let mut meta = bmeta("e", None);
        meta.persistence = Some(crate::browsers::PersistenceMeta::Ephemeral);
        let inner = browser_with_meta(&dir, "e", None).join("profile");
        write_meta(&inner, &meta).unwrap();
        write_meta(&dir.join(ROOT), &meta).unwrap();
        steps.push(SweepStep::RemoveEphemeral(in_browser("e", "profile")));
        steps.push(SweepStep::RemoveEphemeral(PathBuf::from(ROOT)));
        run_sweep(&dir, &steps);
        for (uuid, _) in &cases {
            assert!(
                dir.join(ROOT).join(uuid).join("profile/f").exists(),
                "{uuid} browser removed"
            );
        }
        assert!(
            inner.join("f").exists(),
            "a profile was removed as ephemeral"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn orphan_candidates_are_every_browser_profile_with_its_pre_migration_path() {
        let state = Path::new("/s");
        let scan = crate::browsers::Scan {
            browsers: vec![
                crate::browsers::ScanEntry {
                    name: "a".to_string(),
                    meta: crate::browsers::MetaRead::Ok(bmeta("a", Some("g"))),
                    children: vec!["meta.json".into(), "profile".into()],
                },
                crate::browsers::ScanEntry {
                    name: "b".to_string(),
                    meta: crate::browsers::MetaRead::Missing,
                    children: vec!["profile".into()],
                },
                crate::browsers::ScanEntry {
                    name: ".trash-c-1-0".to_string(),
                    meta: crate::browsers::MetaRead::Ok(bmeta("c", None)),
                    children: vec!["profile".into()],
                },
            ],
            old: vec!["x".to_string()],
        };
        let a = profile_path(&browser_dir(state, "a"));
        let b = profile_path(&browser_dir(state, "b"));
        assert_eq!(
            orphan_candidates(state, &scan),
            vec![
                (a.clone(), vec![a, state.join(OLD_ROOT).join("g")]),
                (b.clone(), vec![b]),
            ]
        );
    }

    // sdlint: proves ProcessLayer "the pinned binary is used when it is on PATH, else the first candidate, and the name used is reported"
    #[cfg(unix)]
    #[test]
    fn resolve_pinned_uses_the_pinned_candidate_when_present() {
        let dir = tmp_dir("pinned-present");
        touch_exec(&dir.join("chromium"));
        touch_exec(&dir.join("google-chrome"));
        let path = std::env::join_paths([&dir]).unwrap();
        assert_eq!(
            resolve_pinned_in(Some("google-chrome"), &path),
            Some(("google-chrome".to_string(), dir.join("google-chrome")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves ProcessLayer "the pinned binary is used when it is on PATH, else the first candidate, and the name used is reported"
    #[cfg(unix)]
    #[test]
    fn resolve_pinned_falls_back_to_the_first_candidate_when_absent() {
        let dir = tmp_dir("pinned-absent");
        touch_exec(&dir.join("chromium-browser"));
        touch_exec(&dir.join("google-chrome"));
        let path = std::env::join_paths([&dir]).unwrap();
        let expected = Some(("chromium-browser".to_string(), dir.join("chromium-browser")));
        assert_eq!(resolve_pinned_in(Some("chromium"), &path), expected);
        assert_eq!(resolve_pinned_in(None, &path), expected);
        // A name that is no candidate is treated as absent.
        assert_eq!(resolve_pinned_in(Some("firefox"), &path), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_pinned_skips_a_pinned_name_that_is_not_executable() {
        let dir = tmp_dir("pinned-not-executable");
        std::fs::write(dir.join("google-chrome"), b"not a program").unwrap();
        touch_exec(&dir.join("chromium-browser"));
        let path = std::env::join_paths([&dir]).unwrap();
        assert_eq!(
            resolve_pinned_in(Some("google-chrome"), &path),
            Some(("chromium-browser".to_string(), dir.join("chromium-browser")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_pinned_finds_nothing_in_an_empty_path() {
        assert_eq!(resolve_pinned_in(None, &OsString::from("")), None);
        assert_eq!(
            resolve_pinned_in(Some("chromium"), &OsString::from("")),
            None
        );
    }

    #[test]
    fn debugging_port_arg_is_zero_without_a_port_and_explicit_with_one() {
        assert_eq!(debugging_port_arg(None), "--remote-debugging-port=0");
        assert_eq!(
            debugging_port_arg(Some(9333)),
            "--remote-debugging-port=9333"
        );
    }

    fn trash_entries(dir: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(TRASH_PREFIX))
            })
            .collect();
        found.sort();
        found
    }

    /// An exit removal of `dir` with no owed old directory.
    fn bare(dir: &Path) -> ExitRemoval {
        ExitRemoval {
            dir: dir.to_path_buf(),
            owed_old: None,
        }
    }

    // sdlint: proves BrowserDirectory "Delete completely of a browser still owed its migration rename also removes the owed old directory, whether it finishes at once or at exit, and keeps it while the browser directory itself could not be moved aside"
    #[test]
    fn remove_all_at_exit_also_removes_the_owed_old_directory() {
        let dir = tmp_dir("exit-owed-old");
        let browser = dir.join("browser-profiles/b1");
        let old = dir.join("browsers/g");
        std::fs::create_dir_all(&browser).unwrap();
        std::fs::write(browser.join("meta.json"), b"{}").unwrap();
        std::fs::create_dir_all(old.join("Default")).unwrap();
        let removal = ExitRemoval {
            dir: browser.clone(),
            owed_old: Some(old.clone()),
        };
        remove_all_at_exit(vec![removal], Instant::now() + EXIT_BUDGET);
        assert!(!browser.exists());
        assert!(!old.exists(), "the owed old directory was left behind");
        assert!(trash_entries(&dir.join("browsers")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_all_at_exit_removes_the_owed_old_directory_of_a_browser_already_gone() {
        // As `Effect::RemoveDir`: a browser directory that is not there
        // (`Removal::Missing`) still takes its owed old directory along.
        let dir = tmp_dir("exit-owed-old-missing");
        let old = dir.join("browsers/g");
        std::fs::create_dir_all(&old).unwrap();
        let removal = ExitRemoval {
            dir: dir.join("browser-profiles/b1"),
            owed_old: Some(old.clone()),
        };
        remove_all_at_exit(vec![removal], Instant::now() + EXIT_BUDGET);
        assert!(!old.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves BrowserDirectory "Delete completely of a browser still owed its migration rename also removes the owed old directory, whether it finishes at once or at exit, and keeps it while the browser directory itself could not be moved aside"
    #[cfg(unix)]
    #[test]
    fn remove_all_at_exit_keeps_the_owed_old_directory_while_the_browser_directory_stays() {
        use std::os::unix::fs::PermissionsExt as _;
        // The browser directory cannot be moved aside (its parent is
        // read-only): it stays, and so must the profile it is owed.
        let dir = tmp_dir("exit-owed-old-stuck");
        let parent = dir.join("browser-profiles");
        let browser = parent.join("b1");
        let old = dir.join("browsers/g");
        std::fs::create_dir_all(&browser).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();
        let stuck = std::fs::rename(&browser, parent.join("probe")).is_err();
        let removal = ExitRemoval {
            dir: browser.clone(),
            owed_old: Some(old.clone()),
        };
        remove_all_at_exit(vec![removal], Instant::now() + EXIT_BUDGET);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Running as root moves anyway; nothing to check then.
        if stuck {
            assert!(browser.exists());
            assert!(
                old.exists(),
                "the owed old directory went without its browser"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_all_at_exit_renames_everything_away_and_deletes_it() {
        let dir = tmp_dir("exit-removes");
        let a = dir.join("a");
        let b = dir.join("b");
        for d in [&a, &b] {
            std::fs::create_dir_all(d.join("profile")).unwrap();
            std::fs::write(d.join("profile/f"), b"x").unwrap();
        }
        remove_all_at_exit(vec![bare(&a), bare(&b)], Instant::now() + EXIT_BUDGET);
        assert!(!a.exists() && !b.exists());
        assert!(trash_entries(&dir).is_empty(), "trash left after the wait");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves ShutdownPath "the exit takes at most 5 s in all, the stop grace included; what it could not delete is left as trash for the next start's sweep"
    #[test]
    fn remove_all_at_exit_stops_waiting_at_the_deadline_and_leaves_the_rest_as_trash() {
        let dir = tmp_dir("exit-deadline");
        let fast = dir.join("fast");
        let slow = dir.join("slow");
        for d in [&fast, &slow] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("f"), b"x").unwrap();
        }
        // The slow deletion blocks until released (or, should the call
        // wrongly wait for it, gives up after HANG without deleting).
        const HANG: Duration = Duration::from_secs(10);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        let budget = Duration::from_secs(1);
        let started = Instant::now();
        remove_all_by(
            &[bare(&fast), bare(&slow)],
            started + budget,
            move |trash| {
                let name = trash.file_name().unwrap().to_string_lossy().into_owned();
                if name.contains("slow") {
                    let held = held.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = held.recv_timeout(HANG);
                } else {
                    std::fs::remove_dir_all(trash).unwrap();
                }
            },
        );
        let took = started.elapsed();
        assert!(took >= budget, "returned before the deadline: {took:?}");
        assert!(
            took < budget + HANG / 2,
            "waited past the deadline: {took:?}"
        );
        let left = trash_entries(&dir);
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(
            left[0]
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("slow"),
            "{left:?}"
        );
        assert!(
            left[0].join("f").exists(),
            "the cut-off trash is not on disk"
        );
        assert!(!fast.exists() && !slow.exists());
        drop(release);
        // The public entry point also returns at once on a deadline in the past.
        let b = dir.join("b");
        std::fs::create_dir_all(&b).unwrap();
        let started = Instant::now();
        remove_all_at_exit(vec![bare(&b)], Instant::now());
        assert!(started.elapsed() < HANG / 2);
        assert!(!b.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves ShutdownPath "the exit stops every process with one shared deadline, also those a stop worker holds, and removes only the directories of ephemeral and doomed browsers, renamed to trash before any delete, each with the old directory it still owes its migration"
    #[test]
    fn remove_all_at_exit_renames_every_directory_before_any_deletion() {
        let dir = tmp_dir("exit-order");
        let dirs: Vec<PathBuf> = (0..3).map(|i| dir.join(format!("d{i}"))).collect();
        for d in &dirs {
            std::fs::create_dir_all(d).unwrap();
        }
        // What each deletion saw when it began; it deletes nothing, so each
        // sees the whole picture.
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let (originals, root) = (dirs.clone(), dir.clone());
        let removals: Vec<ExitRemoval> = dirs.iter().map(|d| bare(d)).collect();
        remove_all_by(
            &removals,
            Instant::now() + Duration::from_secs(30),
            move |_| {
                let originals_gone = originals.iter().all(|d| !d.exists());
                let trash = trash_entries(&root).len();
                record
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((originals_gone, trash));
            },
        );
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(seen, vec![(true, 3); 3]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn orphan_candidates_include_an_old_directory_still_owed_its_rename() {
        let state = Path::new("/s");
        let scan = crate::browsers::Scan {
            browsers: vec![
                // Owed: migrated_from "g", no profile/, browsers/g exists.
                crate::browsers::ScanEntry {
                    name: "a".to_string(),
                    meta: crate::browsers::MetaRead::Ok(bmeta("a", Some("g"))),
                    children: vec!["meta.json".into()],
                },
                // No profile/ and its old directory is gone: nothing to reap.
                crate::browsers::ScanEntry {
                    name: "b".to_string(),
                    meta: crate::browsers::MetaRead::Ok(bmeta("b", Some("h"))),
                    children: vec!["meta.json".into()],
                },
                // Not migrated, no profile/: nothing.
                crate::browsers::ScanEntry {
                    name: "c".to_string(),
                    meta: crate::browsers::MetaRead::Ok(bmeta("c", None)),
                    children: vec!["meta.json".into()],
                },
            ],
            old: vec!["g".to_string()],
        };
        let old = state.join(OLD_ROOT).join("g");
        assert_eq!(
            orphan_candidates(state, &scan),
            vec![(old.clone(), vec![old])]
        );
    }

    fn migration_steps() -> Vec<MigrationStep> {
        vec![
            MigrationStep::CreateMeta(bmeta("u1", Some("g1"))),
            MigrationStep::CreateMeta(bmeta("u2", Some("g2"))),
            MigrationStep::Link {
                group_uuid: "g1".into(),
                browser_uuid: "u1".into(),
            },
            MigrationStep::Rename {
                old: "g1".into(),
                browser_uuid: "u1".into(),
            },
            MigrationStep::Rename {
                old: "g2".into(),
                browser_uuid: "u2".into(),
            },
        ]
    }

    // sdlint: proves StartupMaintenance "the migration writes every meta first, then the links in one state write, then the renames; a crash or failure at any point is finished by the next start, and nothing is deleted"
    #[test]
    fn run_migration_writes_metas_then_links_once_then_renames() {
        let dir = tmp_dir("migrate");
        full_dir(&dir, &format!("{OLD_ROOT}/g1"));
        full_dir(&dir, &format!("{OLD_ROOT}/g2"));
        let mut calls = Vec::new();
        let problems = run_migration(&dir, &migration_steps(), |links| {
            // Metas first, renames only after the write.
            assert!(matches!(
                read_meta(&browser_dir(&dir, "u2")),
                crate::browsers::MetaRead::Ok(_)
            ));
            assert!(
                dir.join(OLD_ROOT).join("g1").exists(),
                "renamed before the write"
            );
            calls.push(links.to_vec());
            true
        });
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(calls, vec![vec![("g1".to_string(), "u1".to_string())]]);
        for (old, uuid) in [("g1", "u1"), ("g2", "u2")] {
            assert!(profile_path(&browser_dir(&dir, uuid)).join("f").exists());
            assert!(!dir.join(OLD_ROOT).join(old).exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves StartupMaintenance "the migration writes every meta first, then the links in one state write, then the renames; a crash or failure at any point is finished by the next start, and nothing is deleted"
    #[test]
    fn run_migration_renames_nothing_when_the_state_write_fails() {
        let dir = tmp_dir("migrate-write-fails");
        full_dir(&dir, &format!("{OLD_ROOT}/g1"));
        full_dir(&dir, &format!("{OLD_ROOT}/g2"));
        let problems = run_migration(&dir, &migration_steps(), |_| false);
        assert!(
            problems.is_empty(),
            "the write reports itself: {problems:?}"
        );
        assert!(dir.join(OLD_ROOT).join("g1").join("f").exists());
        assert!(dir.join(OLD_ROOT).join("g2").join("f").exists());
        // The metas stay: the next start reuses them (replay).
        assert!(matches!(
            read_meta(&browser_dir(&dir, "u1")),
            crate::browsers::MetaRead::Ok(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_migration_reports_a_failed_rename_and_does_the_others() {
        let dir = tmp_dir("migrate-rename-fails");
        // g1 is gone, so its rename fails; g2 still moves.
        full_dir(&dir, &format!("{OLD_ROOT}/g2"));
        let problems = run_migration(&dir, &migration_steps(), |_| true);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("g1"), "{problems:?}");
        assert!(profile_path(&browser_dir(&dir, "u2")).join("f").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_migration_skips_link_and_rename_of_a_meta_it_could_not_write() {
        let dir = tmp_dir("migrate-meta-fails");
        full_dir(&dir, &format!("{OLD_ROOT}/g1"));
        // The root is a file: no browser directory can be made.
        std::fs::write(dir.join(ROOT), b"").unwrap();
        let mut links_seen = None;
        let problems = run_migration(&dir, &migration_steps(), |links| {
            links_seen = Some(links.to_vec());
            true
        });
        assert_eq!(links_seen, Some(Vec::new()));
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(dir.join(OLD_ROOT).join("g1").join("f").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_existing_failing_keeps_the_directory() {
        let dir = tmp_dir("spawn-linked-fails");
        write_meta(&browser_dir(&dir, "u1"), &bmeta("u1", None)).unwrap();
        let got = spawn_existing(&dir, "u1", |_| Err::<(), _>(BrowserError::NoBinary));
        assert!(got.is_err());
        assert!(browser_dir(&dir, "u1").join("meta.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_existing_finishes_an_owed_migration_rename_first() {
        let dir = tmp_dir("spawn-owed-rename");
        write_meta(&browser_dir(&dir, "u1"), &bmeta("u1", Some("g1"))).unwrap();
        full_dir(&dir, &format!("{OLD_ROOT}/g1"));
        let got = spawn_existing(&dir, "u1", |profile| Ok(profile.join("f").exists()));
        assert!(got.unwrap(), "spawned before the old profile was moved in");
        assert!(!dir.join(OLD_ROOT).join("g1").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_existing_never_renames_a_migrated_from_that_leaves_the_old_root() {
        let dir = tmp_dir("spawn-bad-old-name");
        write_meta(&browser_dir(&dir, "u1"), &bmeta("u1", Some("../x"))).unwrap();
        // `browsers/../x` names this directory: it must not become the profile.
        full_dir(&dir, "x");
        std::fs::create_dir_all(dir.join(OLD_ROOT)).unwrap();
        let got = spawn_existing(&dir, "u1", |profile| Ok(profile.join("f").exists()));
        assert!(
            !got.unwrap(),
            "a directory outside the old root was moved in"
        );
        assert!(dir.join("x").join("f").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn orphan_candidates_ignore_a_migrated_from_that_leaves_the_old_root() {
        let state = Path::new("/s");
        let scan = crate::browsers::Scan {
            browsers: vec![
                crate::browsers::ScanEntry {
                    name: "a".to_string(),
                    meta: crate::browsers::MetaRead::Ok(bmeta("a", Some("../x"))),
                    children: vec!["meta.json".into(), "profile".into()],
                },
                crate::browsers::ScanEntry {
                    name: "b".to_string(),
                    meta: crate::browsers::MetaRead::Ok(bmeta("b", Some("a/b"))),
                    children: vec!["meta.json".into()],
                },
            ],
            old: vec!["a/b".to_string()],
        };
        let a = profile_path(&browser_dir(state, "a"));
        assert_eq!(orphan_candidates(state, &scan), vec![(a.clone(), vec![a])]);
    }

    #[test]
    fn a_failed_owed_rename_names_both_directories() {
        let err = BrowserError::Migration {
            old: PathBuf::from("/s/browsers/g1"),
            target: PathBuf::from("/s/browser-profiles/u1/profile"),
            error: std::io::Error::from_raw_os_error(libc::EXDEV),
        };
        let text = err.to_string();
        assert!(text.contains("/s/browsers/g1"), "{text}");
        assert!(text.contains("/s/browser-profiles/u1/profile"), "{text}");
        assert!(text.contains("by hand"), "{text}");
    }

    #[test]
    fn run_migration_reports_a_failed_rename_with_both_directories() {
        let dir = tmp_dir("migrate-rename-text");
        full_dir(&dir, &format!("{OLD_ROOT}/g1"));
        // The target's parent is a file: the rename cannot land.
        std::fs::create_dir_all(dir.join(ROOT)).unwrap();
        std::fs::write(browser_dir(&dir, "u1"), b"").unwrap();
        let steps = vec![crate::browsers::MigrationStep::Rename {
            old: "g1".to_string(),
            browser_uuid: "u1".to_string(),
        }];
        let problems = run_migration(&dir, &steps, |_| true);
        assert_eq!(problems.len(), 1, "{problems:?}");
        let old = dir.join(OLD_ROOT).join("g1");
        let target = profile_path(&browser_dir(&dir, "u1"));
        assert!(
            problems[0].contains(&old.display().to_string()),
            "{problems:?}"
        );
        assert!(
            problems[0].contains(&target.display().to_string()),
            "{problems:?}"
        );
        assert!(problems[0].contains("by hand"), "{problems:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_existing_with_the_old_profile_gone_spawns_fresh() {
        let dir = tmp_dir("spawn-old-gone");
        write_meta(&browser_dir(&dir, "u1"), &bmeta("u1", Some("g1"))).unwrap();
        let got = spawn_existing(&dir, "u1", |profile| Ok(profile.to_path_buf()));
        assert_eq!(got.unwrap(), profile_path(&browser_dir(&dir, "u1")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves ProcessLayer "a start before the browser's profile is in place first puts a set-aside profile.old back, or retries an owed migration rename; if that fails the browser is not started and nothing is deleted"
    #[cfg(unix)]
    #[test]
    fn spawn_existing_does_not_spawn_when_the_owed_rename_fails() {
        use std::os::unix::fs::PermissionsExt as _;
        // SAFETY: `geteuid` is a pure read of the calling process's identity.
        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores the directory permissions this relies on
        }
        let dir = tmp_dir("spawn-owed-rename-fails");
        write_meta(&browser_dir(&dir, "u1"), &bmeta("u1", Some("g1"))).unwrap();
        full_dir(&dir, &format!("{OLD_ROOT}/g1"));
        let old_root = dir.join(OLD_ROOT);
        std::fs::set_permissions(&old_root, std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut spawned = false;
        let got = spawn_existing(&dir, "u1", |_| {
            spawned = true;
            Ok(())
        });
        std::fs::set_permissions(&old_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(got, Err(BrowserError::Migration { .. })));
        assert!(
            !spawned,
            "spawned on a fresh profile while the old one waits"
        );
        assert!(old_root.join("g1").join("f").exists());
        assert!(!profile_path(&browser_dir(&dir, "u1")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves ProcessLayer "a start before the browser's profile is in place first puts a set-aside profile.old back, or retries an owed migration rename; if that fails the browser is not started and nothing is deleted"
    #[test]
    fn spawn_existing_renames_a_set_aside_profile_back_before_spawning() {
        let dir = tmp_dir("spawn-restore-old");
        let browser = browser_dir(&dir, "u1");
        write_meta(&browser, &bmeta("u1", None)).unwrap();
        full_dir(&browser, "profile.old");
        let got = spawn_existing(&dir, "u1", |profile| Ok(profile.join("f").exists()));
        assert!(
            got.unwrap(),
            "spawned on a fresh profile next to profile.old"
        );
        assert!(!browser.join("profile.old").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_existing_restores_profile_old_even_without_a_readable_meta() {
        let dir = tmp_dir("spawn-restore-old-no-meta");
        let browser = browser_dir(&dir, "u1");
        full_dir(&browser, "profile.old");
        std::fs::write(browser.join("meta.json"), b"{").unwrap();
        let got = spawn_existing(&dir, "u1", |profile| Ok(profile.join("f").exists()));
        assert!(
            got.unwrap(),
            "spawned on a fresh profile next to profile.old"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_existing_restores_profile_old_and_leaves_an_owed_old_directory() {
        let dir = tmp_dir("spawn-restore-old-and-owed");
        let browser = browser_dir(&dir, "u1");
        write_meta(&browser, &bmeta("u1", Some("g1"))).unwrap();
        std::fs::create_dir_all(browser.join("profile.old")).unwrap();
        std::fs::write(browser.join("profile.old/kept"), b"x").unwrap();
        full_dir(&dir, &format!("{OLD_ROOT}/g1"));
        let got = spawn_existing(&dir, "u1", |profile| Ok(profile.join("kept").exists()));
        assert!(got.unwrap(), "profile.old was not the profile spawned on");
        assert!(dir.join(OLD_ROOT).join("g1/f").exists(), "old dir moved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // sdlint: proves ProcessLayer "a start before the browser's profile is in place first puts a set-aside profile.old back, or retries an owed migration rename; if that fails the browser is not started and nothing is deleted"
    #[test]
    fn spawn_existing_does_not_spawn_when_restoring_profile_old_fails() {
        let dir = tmp_dir("spawn-restore-old-fails");
        let browser = browser_dir(&dir, "u1");
        write_meta(&browser, &bmeta("u1", Some("g1"))).unwrap();
        full_dir(&browser, "profile.old");
        full_dir(&dir, &format!("{OLD_ROOT}/g1"));
        let mut spawned = false;
        let got = spawn_existing_by(
            &dir,
            "u1",
            |_| {
                spawned = true;
                Ok(())
            },
            |_, _| Err(std::io::Error::other("EXDEV")),
        );
        let Err(err) = got else {
            panic!("started although profile.old could not be put back")
        };
        assert!(matches!(err, BrowserError::Restore(..)), "{err:?}");
        assert!(
            err.to_string().contains(&browser.display().to_string()),
            "{err}"
        );
        assert!(!spawned, "spawned on a fresh profile next to profile.old");
        assert!(browser.join("profile.old/f").exists(), "profile.old lost");
        assert!(!profile_path(&browser).exists(), "a profile was made");
        assert!(dir.join(OLD_ROOT).join("g1/f").exists(), "old dir lost");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_existing_does_not_spawn_when_the_owed_rename_fails_whoever_runs_it() {
        let dir = tmp_dir("spawn-owed-rename-fails-injected");
        write_meta(&browser_dir(&dir, "u1"), &bmeta("u1", Some("g1"))).unwrap();
        full_dir(&dir, &format!("{OLD_ROOT}/g1"));
        let mut spawned = false;
        let got = spawn_existing_by(
            &dir,
            "u1",
            |_| {
                spawned = true;
                Ok(())
            },
            |_, _| Err(std::io::Error::other("EXDEV")),
        );
        assert!(matches!(got, Err(BrowserError::Migration { .. })));
        assert!(!spawned);
        assert!(dir.join(OLD_ROOT).join("g1/f").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn browser_profile_directories_are_created_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tmp_dir("profile-mode");
        let profile = profile_path(&browser_dir(&dir, "u1"));
        create_profile_dir(&profile).unwrap();
        for path in [profile.parent().unwrap(), profile.as_path()] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", path.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
