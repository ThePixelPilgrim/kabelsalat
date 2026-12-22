//! Offering a restart when the binary on disk was replaced, and putting the
//! window back where it was.
//!
//! Pure over the facts it is handed — a fingerprint of the binary, the text
//! of niri's replies, a handoff file below a directory a test passes in —
//! plus thin runners at the end for `stat`, niri's socket and `exec`. No
//! GTK: `src/app.rs` owns the timer, the button and the window calls, and
//! `src/lib.rs` execs once the main loop has returned.
//!
//! The restart itself is an `exec` of the binary's path in place: same pid,
//! same environment, same arguments. A second process could not start while
//! this one still owns the application id, and the unchanged pid is what
//! lets the new process recognise both its handoff and its window.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

// --- the binary watch -------------------------------------------------------

/// What identifies one build of the binary on disk. A replacement by rename
/// (`cargo install`) changes the inode; a rewrite in place (`cargo build`)
/// changes size or mtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    /// Seconds and nanoseconds.
    pub mtime: (i64, i64),
}

/// Decides when a restart is on offer: the binary differs from the one this
/// process started from *and* looked the same at two observations in a row,
/// so a file still being written is not offered half-done. Pure.
#[derive(Debug)]
pub struct BinaryWatch {
    start: Option<Fingerprint>,
    last: Option<Fingerprint>,
}

impl BinaryWatch {
    /// `start` is the binary as it was when this process started; without
    /// it nothing can be compared and nothing is ever offered.
    pub fn new(start: Option<Fingerprint>) -> Self {
        Self { start, last: start }
    }

    /// Record the binary as it is now (`None`: missing or unreadable) and
    /// say whether a restart is on offer.
    pub fn observe(&mut self, now: Option<Fingerprint>) -> bool {
        let settled = self.last == now;
        self.last = now;
        match (self.start, now) {
            (Some(start), Some(now)) => now != start && settled,
            _ => false,
        }
    }
}

/// The path to restart from, given what `current_exe` reports. Once the
/// running binary has been unlinked, Linux appends " (deleted)" to the
/// `/proc/self/exe` link; the new build sits at the path without it.
pub fn exe_path(raw: &Path) -> PathBuf {
    match raw.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(stripped) => PathBuf::from(stripped),
        None => raw.to_path_buf(),
    }
}

/// The fingerprint of the file at `path`, `None` when it cannot be read.
pub fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    Some(Fingerprint {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.size(),
        mtime: (meta.mtime(), meta.mtime_nsec()),
    })
}

/// The primary-menu entry. A restart is always possible; the entry says
/// when there is a reason for one.
pub fn menu_label(offered: bool) -> &'static str {
    if offered {
        "Restart kabelsalat — new version installed"
    } else {
        "Restart kabelsalat"
    }
}

/// Tooltip of the header-bar button that appears with the offer.
pub const BUTTON_TOOLTIP: &str = "A new version is installed — restart to use it. \
     Tabs and their sessions stay; browser and Android panes restart.";

/// kabelsalat's directory below `$XDG_RUNTIME_DIR`, given that variable.
pub fn runtime_dir_in(xdg_runtime_dir: Option<std::ffi::OsString>) -> Option<PathBuf> {
    xdg_runtime_dir
        .filter(|dir| !dir.is_empty())
        .map(|dir| PathBuf::from(dir).join("kabelsalat"))
}

// --- the handoff ------------------------------------------------------------

/// What the old process tells the new one about its window. Written just
/// before the exec and taken (read and removed) once by the new process; a
/// normal start finds none and places nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Handoff {
    /// The process the handoff is for. `exec` keeps the pid, so a file left
    /// behind by a restart that never came back does not match a later
    /// start.
    pub pid: u32,
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
    pub fullscreen: bool,
    /// Where the window sat under niri; `None` on any other compositor.
    #[serde(default)]
    pub niri: Option<NiriPlace>,
}

/// The handoff file below kabelsalat's runtime directory.
pub fn handoff_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("restart.json")
}

pub fn write_handoff(path: &Path, handoff: &Handoff) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let text = serde_json::to_string(handoff).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Read and remove the handoff. Whatever is found is removed; it is
/// returned only when it parses and was written for `pid`.
pub fn take_handoff(path: &Path, pid: u32) -> Option<Handoff> {
    let text = std::fs::read_to_string(path).ok()?;
    let _ = std::fs::remove_file(path);
    let handoff: Handoff = serde_json::from_str(&text).ok()?;
    (handoff.pid == pid).then_some(handoff)
}

// --- niri: reading ----------------------------------------------------------

/// One entry of niri's `Windows` reply, as far as it is needed here.
#[derive(Debug, Clone, Deserialize)]
pub struct NiriWindow {
    pub id: u64,
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub pid: Option<i64>,
    #[serde(default)]
    pub workspace_id: Option<u64>,
    #[serde(default)]
    pub is_focused: bool,
    #[serde(default)]
    pub is_floating: bool,
    pub layout: NiriLayout,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NiriLayout {
    /// Column and row, both from 1; `None` for a floating window.
    #[serde(default)]
    pub pos_in_scrolling_layout: Option<(usize, usize)>,
    pub window_size: (i32, i32),
    /// Set for a floating window.
    #[serde(default)]
    pub tile_pos_in_workspace_view: Option<(f64, f64)>,
}

/// One entry of niri's `Workspaces` reply.
#[derive(Debug, Clone, Deserialize)]
pub struct NiriWorkspace {
    pub id: u64,
    pub idx: u8,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub output: Option<String>,
}

/// The payload of an `{"Ok": {"<kind>": ...}}` reply.
fn reply_payload<T: for<'de> Deserialize<'de>>(reply: &str, kind: &str) -> Result<T, String> {
    let value: Value = serde_json::from_str(reply).map_err(|e| format!("niri reply: {e}"))?;
    if let Some(err) = value.get("Err") {
        return Err(format!("niri: {err}"));
    }
    let payload = value
        .get("Ok")
        .and_then(|ok| ok.get(kind))
        .ok_or_else(|| format!("niri reply carries no {kind}"))?;
    serde_json::from_value(payload.clone()).map_err(|e| format!("niri {kind}: {e}"))
}

pub fn parse_windows(reply: &str) -> Result<Vec<NiriWindow>, String> {
    reply_payload(reply, "Windows")
}

pub fn parse_workspaces(reply: &str) -> Result<Vec<NiriWorkspace>, String> {
    reply_payload(reply, "Workspaces")
}

/// This process's window: the application has exactly one toplevel.
pub fn own_window<'a>(windows: &'a [NiriWindow], pid: u32, app_id: &str) -> Option<&'a NiriWindow> {
    windows
        .iter()
        .find(|w| w.pid == Some(i64::from(pid)) && w.app_id.as_deref() == Some(app_id))
}

/// Where a window sat under niri, in terms that outlive the window: its id
/// dies with it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NiriPlace {
    pub workspace_id: Option<u64>,
    pub workspace_name: Option<String>,
    pub workspace_idx: Option<u8>,
    pub output: Option<String>,
    pub floating: bool,
    pub floating_pos: Option<(f64, f64)>,
    /// From 1, as niri counts.
    pub column: Option<usize>,
    pub row: Option<usize>,
    /// How many windows the column held, this one included.
    pub column_len: usize,
    pub width: i32,
    pub height: i32,
    pub focused: bool,
}

/// The place of `window` among `windows`. Pure.
pub fn niri_place(
    window: &NiriWindow,
    windows: &[NiriWindow],
    workspaces: &[NiriWorkspace],
) -> NiriPlace {
    let workspace = workspaces
        .iter()
        .find(|ws| Some(ws.id) == window.workspace_id);
    let position = window.layout.pos_in_scrolling_layout;
    let column_len = match position {
        Some((column, _)) => windows
            .iter()
            .filter(|w| w.workspace_id == window.workspace_id && !w.is_floating)
            .filter(|w| w.layout.pos_in_scrolling_layout.map(|p| p.0) == Some(column))
            .count()
            .max(1),
        None => 1,
    };
    NiriPlace {
        workspace_id: window.workspace_id,
        workspace_name: workspace.and_then(|ws| ws.name.clone()),
        workspace_idx: workspace.map(|ws| ws.idx),
        output: workspace.and_then(|ws| ws.output.clone()),
        floating: window.is_floating,
        floating_pos: window.layout.tile_pos_in_workspace_view,
        column: position.map(|p| p.0),
        row: position.map(|p| p.1),
        column_len,
        width: window.layout.window_size.0,
        height: window.layout.window_size.1,
        focused: window.is_focused,
    }
}

// --- niri: the plan ---------------------------------------------------------

/// The actions that put the freshly opened `window` back at `place`, in
/// order. Each is the payload of an `Action` request, in exactly the shape
/// niri's own CLI sends. Pure.
///
/// Workspace, floating state, position and size are set by window id and
/// disturb nothing. The column index and the row inside a shared column
/// exist in niri only as actions on the *focused* column and window, so
/// they are restored only when the old window had the focus — which it has
/// when its restart button was clicked — by focusing the new one first.
pub fn niri_plan(
    place: &NiriPlace,
    window: &NiriWindow,
    workspaces: &[NiriWorkspace],
) -> Vec<Value> {
    let id = window.id;
    let mut plan = Vec::new();

    let current = workspaces
        .iter()
        .find(|ws| Some(ws.id) == window.workspace_id);
    let by_id = place
        .workspace_id
        .filter(|id| workspaces.iter().any(|ws| ws.id == *id));
    let move_to = |reference: Value| {
        json!({"MoveWindowToWorkspace": {
            "window_id": id, "reference": reference, "focus": place.focused
        }})
    };
    match (by_id, &place.workspace_name, place.workspace_idx) {
        (Some(target), _, _) => {
            if window.workspace_id != Some(target) {
                plan.push(move_to(json!({"Id": target})));
            }
        }
        // niri drops an empty unnamed workspace, so the id can be gone.
        (None, Some(name), _) => {
            if current.and_then(|ws| ws.name.as_ref()) != Some(name) {
                plan.push(move_to(json!({"Name": name})));
            }
        }
        (None, None, Some(idx)) => {
            if let Some(output) = &place.output
                && current.and_then(|ws| ws.output.as_ref()) != Some(output)
            {
                plan.push(json!({"MoveWindowToMonitor": {"id": id, "output": output}}));
            }
            plan.push(move_to(json!({"Index": idx})));
        }
        (None, None, None) => {}
    }

    let width = json!({"SetWindowWidth": {"id": id, "change": {"SetFixed": place.width}}});
    let height = json!({"SetWindowHeight": {"id": id, "change": {"SetFixed": place.height}}});

    if place.floating {
        if !window.is_floating {
            plan.push(json!({"MoveWindowToFloating": {"id": id}}));
        }
        if let Some((x, y)) = place.floating_pos {
            plan.push(json!({"MoveFloatingWindow": {
                "id": id, "x": {"SetFixed": x}, "y": {"SetFixed": y}
            }}));
        }
        plan.push(width);
        plan.push(height);
        return plan;
    }

    if window.is_floating {
        plan.push(json!({"MoveWindowToTiling": {"id": id}}));
    }
    plan.push(width);
    let (Some(column), true) = (place.column, place.focused) else {
        return plan;
    };
    plan.push(json!({"FocusWindow": {"id": id}}));
    plan.push(json!({"MoveColumnToIndex": {"index": column}}));
    if place.column_len > 1 {
        // The old column mates closed ranks and now sit one column to the
        // right: join them, which lands at the bottom, and climb to the row.
        plan.push(json!({"ConsumeOrExpelWindowRight": {"id": id}}));
        let row = place
            .row
            .unwrap_or(place.column_len)
            .clamp(1, place.column_len);
        for _ in row..place.column_len {
            plan.push(json!({"MoveWindowUp": {}}));
        }
        // A lone window fills its column; only a shared one has a height.
        plan.push(height);
    }
    plan
}

pub fn windows_request() -> String {
    "\"Windows\"\n".to_string()
}

pub fn workspaces_request() -> String {
    "\"Workspaces\"\n".to_string()
}

/// The request line for one action of `niri_plan`.
pub fn action_request(action: &Value) -> String {
    format!("{}\n", json!({"Action": action}))
}

/// Whether niri accepted an action.
pub fn check_handled(reply: &str) -> Result<(), String> {
    let value: Value = serde_json::from_str(reply).map_err(|e| format!("niri reply: {e}"))?;
    match value.get("Ok") {
        Some(_) => Ok(()),
        None => Err(format!("niri: {}", value.get("Err").unwrap_or(&value))),
    }
}

// --- I/O: stat, niri's socket, exec -----------------------------------------

/// How long one request to niri may take.
const NIRI_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the new process waits for niri to list its window.
const NIRI_WINDOW_WAIT: Duration = Duration::from_secs(10);
const NIRI_WINDOW_POLL: Duration = Duration::from_millis(100);

/// The binary this process started from, resolved once at start-up while
/// `/proc/self/exe` still names it.
static START: OnceLock<(PathBuf, Option<Fingerprint>)> = OnceLock::new();

/// Record the binary's path and fingerprint. Call first thing in `run()`.
pub fn init() {
    START.get_or_init(|| match std::env::current_exe() {
        Ok(raw) => {
            let path = exe_path(&raw);
            let print = fingerprint(&path);
            (path, print)
        }
        Err(_) => (PathBuf::new(), None),
    });
}

/// A watch on the binary this process started from.
pub fn watch() -> BinaryWatch {
    BinaryWatch::new(START.get().and_then(|(_, print)| *print))
}

/// The binary on disk as it is now.
pub fn current_fingerprint() -> Option<Fingerprint> {
    fingerprint(&START.get()?.0)
}

/// Where the handoff goes, `None` without `$XDG_RUNTIME_DIR`.
pub fn handoff_file() -> Option<PathBuf> {
    runtime_dir_in(std::env::var_os("XDG_RUNTIME_DIR")).map(|dir| handoff_path(&dir))
}

static REQUESTED: AtomicBool = AtomicBool::new(false);

/// Ask for an exec of the binary once the main loop has returned.
pub fn request() {
    REQUESTED.store(true, Ordering::SeqCst);
}

/// Replace this process by the binary on disk if a restart was requested.
/// Returns only when none was, or with the reason the exec failed.
pub fn exec_if_requested(args: &[String]) -> Option<std::io::Error> {
    use std::os::unix::process::CommandExt;
    if !REQUESTED.load(Ordering::SeqCst) {
        return None;
    }
    let (path, _) = START.get()?;
    reap_children();
    Some(
        std::process::Command::new(path)
            .args(args.iter().skip(1))
            .exec(),
    )
}

/// Collect the children that died with the window (the tmux clients of the
/// terminals), so they are not left as zombies of the exec'd process, which
/// knows nothing of them. Bounded: whatever outlives the wait stays.
fn reap_children() {
    let deadline = Instant::now() + Duration::from_millis(300);
    loop {
        let mut status = 0;
        // SAFETY: waitpid with a valid status pointer and WNOHANG.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        match pid {
            p if p > 0 => continue,
            0 if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => return,
        }
    }
}

/// niri's socket, when this session runs under niri.
pub fn niri_socket() -> Option<PathBuf> {
    std::env::var_os("NIRI_SOCKET")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// One request line to niri, one reply line back.
fn niri_request(socket: &Path, request: &str) -> Result<String, String> {
    let fail = |e: std::io::Error| format!("{}: {e}", socket.display());
    let mut stream = UnixStream::connect(socket).map_err(fail)?;
    stream.set_read_timeout(Some(NIRI_TIMEOUT)).map_err(fail)?;
    stream.set_write_timeout(Some(NIRI_TIMEOUT)).map_err(fail)?;
    stream.write_all(request.as_bytes()).map_err(fail)?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).map_err(fail)?;
    Ok(reply)
}

fn niri_state(socket: &Path) -> Result<(Vec<NiriWindow>, Vec<NiriWorkspace>), String> {
    let windows = parse_windows(&niri_request(socket, &windows_request())?)?;
    let workspaces = parse_workspaces(&niri_request(socket, &workspaces_request())?)?;
    Ok((windows, workspaces))
}

/// Where this process's window sits under niri right now.
pub fn niri_snapshot(socket: &Path, pid: u32, app_id: &str) -> Result<NiriPlace, String> {
    let (windows, workspaces) = niri_state(socket)?;
    let window = own_window(&windows, pid, app_id).ok_or("niri lists no window of this process")?;
    Ok(niri_place(window, &windows, &workspaces))
}

/// Wait for niri to list this process's window, then put it back at
/// `place`. Blocks for up to `NIRI_WINDOW_WAIT`: call from a worker thread.
pub fn niri_restore(
    socket: &Path,
    place: &NiriPlace,
    pid: u32,
    app_id: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + NIRI_WINDOW_WAIT;
    let (window, workspaces) = loop {
        let (windows, workspaces) = niri_state(socket)?;
        if let Some(window) = own_window(&windows, pid, app_id) {
            break (window.clone(), workspaces);
        }
        if Instant::now() >= deadline {
            return Err("niri never listed the restarted window".to_string());
        }
        std::thread::sleep(NIRI_WINDOW_POLL);
    };
    for action in niri_plan(place, &window, &workspaces) {
        check_handled(&niri_request(socket, &action_request(&action))?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kabelsalat-restart-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn print(ino: u64) -> Fingerprint {
        Fingerprint {
            dev: 1,
            ino,
            size: 100,
            mtime: (5, 0),
        }
    }

    // --- the binary watch ---------------------------------------------------

    #[test]
    fn an_unchanged_binary_is_never_offered() {
        let mut watch = BinaryWatch::new(Some(print(1)));
        assert!(!watch.observe(Some(print(1))));
        assert!(!watch.observe(Some(print(1))));
    }

    #[test]
    fn a_replaced_binary_is_offered_once_it_has_settled() {
        let mut watch = BinaryWatch::new(Some(print(1)));
        // First sighting of the new file: it may still be being written.
        assert!(!watch.observe(Some(print(2))));
        // Same again one tick later: settled.
        assert!(watch.observe(Some(print(2))));
        assert!(watch.observe(Some(print(2))));
    }

    #[test]
    fn a_binary_still_being_written_is_not_offered() {
        let mut watch = BinaryWatch::new(Some(print(1)));
        let mut growing = print(1);
        for size in [200, 300, 400] {
            growing.size = size;
            assert!(!watch.observe(Some(growing)), "size {size}");
        }
        assert!(watch.observe(Some(growing)));
    }

    #[test]
    fn a_missing_binary_is_not_offered() {
        let mut watch = BinaryWatch::new(Some(print(1)));
        assert!(!watch.observe(None));
        assert!(!watch.observe(None));
        // Gone and back with the old identity (a bind mount flickering).
        assert!(!watch.observe(Some(print(1))));
        assert!(!watch.observe(Some(print(1))));
    }

    #[test]
    fn without_a_start_fingerprint_nothing_is_ever_offered() {
        let mut watch = BinaryWatch::new(None);
        assert!(!watch.observe(Some(print(2))));
        assert!(!watch.observe(Some(print(2))));
    }

    #[test]
    fn a_rebuild_back_to_the_start_identity_withdraws_the_offer() {
        let mut watch = BinaryWatch::new(Some(print(1)));
        watch.observe(Some(print(2)));
        assert!(watch.observe(Some(print(2))));
        assert!(!watch.observe(Some(print(1))));
    }

    #[test]
    fn the_deleted_suffix_of_a_replaced_binary_is_dropped() {
        assert_eq!(
            exe_path(Path::new("/home/u/.cargo/bin/kabelsalat (deleted)")),
            PathBuf::from("/home/u/.cargo/bin/kabelsalat")
        );
        assert_eq!(
            exe_path(Path::new("/usr/bin/kabelsalat")),
            PathBuf::from("/usr/bin/kabelsalat")
        );
    }

    #[test]
    fn fingerprint_reads_a_file_and_tells_a_replacement_apart() {
        let dir = tmp_dir("fingerprint");
        let exe = dir.join("kabelsalat");
        std::fs::write(&exe, b"old").unwrap();
        let before = fingerprint(&exe).expect("file exists");
        assert_eq!(fingerprint(&exe), Some(before));
        // Replaced the way cargo install does it: a new file renamed over.
        let new = dir.join("kabelsalat.new");
        std::fs::write(&new, b"newer").unwrap();
        std::fs::rename(&new, &exe).unwrap();
        assert_ne!(fingerprint(&exe), Some(before));
        assert_eq!(fingerprint(&dir.join("absent")), None);
    }

    #[test]
    fn the_menu_entry_says_when_a_new_version_is_waiting() {
        assert_eq!(menu_label(false), "Restart kabelsalat");
        assert_eq!(
            menu_label(true),
            "Restart kabelsalat — new version installed"
        );
        assert!(BUTTON_TOOLTIP.contains("new version"));
    }

    #[test]
    fn the_runtime_dir_is_kabelsalats_own_below_xdg_runtime_dir() {
        assert_eq!(
            runtime_dir_in(Some("/run/user/1000".into())),
            Some(PathBuf::from("/run/user/1000/kabelsalat"))
        );
        assert_eq!(runtime_dir_in(None), None);
        assert_eq!(runtime_dir_in(Some("".into())), None);
    }

    // --- the handoff --------------------------------------------------------

    fn handoff(pid: u32) -> Handoff {
        Handoff {
            pid,
            width: 1472,
            height: 941,
            maximized: false,
            fullscreen: true,
            niri: None,
        }
    }

    #[test]
    fn the_handoff_lives_in_the_runtime_dir() {
        assert_eq!(
            handoff_path(Path::new("/run/user/1000/kabelsalat")),
            PathBuf::from("/run/user/1000/kabelsalat/restart.json")
        );
    }

    #[test]
    fn a_handoff_is_taken_once_by_the_process_it_was_written_for() {
        let path = handoff_path(&tmp_dir("take"));
        write_handoff(&path, &handoff(42)).unwrap();
        assert_eq!(take_handoff(&path, 42), Some(handoff(42)));
        assert!(!path.exists());
        assert_eq!(take_handoff(&path, 42), None);
    }

    #[test]
    fn a_handoff_for_another_process_is_dropped_and_removed() {
        // exec keeps the pid; a file left by a restart that never came back
        // must not place the window of a later, ordinary start.
        let path = handoff_path(&tmp_dir("stale"));
        write_handoff(&path, &handoff(42)).unwrap();
        assert_eq!(take_handoff(&path, 43), None);
        assert!(!path.exists());
    }

    #[test]
    fn an_unreadable_handoff_is_dropped_and_removed() {
        let path = handoff_path(&tmp_dir("garbage"));
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(take_handoff(&path, 42), None);
        assert!(!path.exists());
    }

    #[test]
    fn writing_a_handoff_creates_its_directory() {
        let path = handoff_path(&tmp_dir("mkdir").join("deeper"));
        write_handoff(&path, &handoff(1)).unwrap();
        assert!(path.exists());
    }

    // --- niri: reading ------------------------------------------------------

    const APP: &str = "de.nereide.kabelsalat";

    /// A tiled window as niri 26.04 prints it.
    fn window(id: u64, pid: i32, workspace: u64, column: usize, row: usize) -> serde_json::Value {
        json!({
            "id": id, "title": "kabelsalat", "app_id": APP, "pid": pid,
            "workspace_id": workspace, "is_focused": false, "is_floating": false,
            "is_urgent": false,
            "layout": {
                "pos_in_scrolling_layout": [column, row],
                "tile_size": [1472.0, 941.3333333333334],
                "window_size": [1472, 941],
                "tile_pos_in_workspace_view": null,
                "window_offset_in_tile": [0.0, 0.0]
            },
            "focus_timestamp": {"secs": 184100, "nanos": 904983207}
        })
    }

    fn windows(list: Vec<serde_json::Value>) -> Vec<NiriWindow> {
        parse_windows(&json!({"Ok": {"Windows": list}}).to_string()).unwrap()
    }

    fn workspaces() -> Vec<NiriWorkspace> {
        parse_workspaces(
            &json!({"Ok": {"Workspaces": [
                {"id": 3, "idx": 2, "name": null, "output": "eDP-1", "is_urgent": false,
                 "is_active": true, "is_focused": true, "active_window_id": 89},
                {"id": 7, "idx": 1, "name": "dev", "output": "DP-2", "is_urgent": false,
                 "is_active": true, "is_focused": false, "active_window_id": null}
            ]}})
            .to_string(),
        )
        .unwrap()
    }

    #[test]
    fn niri_replies_parse_and_errors_are_reported() {
        let all = windows(vec![window(89, 500, 3, 2, 1)]);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, 89);
        assert_eq!(workspaces().len(), 2);
        assert!(parse_windows(r#"{"Err":"nope"}"#).is_err());
        assert!(parse_windows("garbage").is_err());
        assert!(parse_workspaces(r#"{"Ok":{"Windows":[]}}"#).is_err());
    }

    #[test]
    fn a_window_without_app_id_pid_or_workspace_still_parses() {
        let mut odd = window(1, 1, 1, 1, 1);
        odd["app_id"] = json!(null);
        odd["pid"] = json!(null);
        odd["workspace_id"] = json!(null);
        odd["layout"]["pos_in_scrolling_layout"] = json!(null);
        assert_eq!(windows(vec![odd]).len(), 1);
    }

    #[test]
    fn the_own_window_is_the_one_with_this_pid_and_app_id() {
        let mut other_app = window(2, 500, 3, 1, 1);
        other_app["app_id"] = json!("org.other");
        let all = windows(vec![
            window(1, 499, 3, 1, 1),
            other_app,
            window(89, 500, 3, 2, 1),
        ]);
        assert_eq!(own_window(&all, 500, APP).map(|w| w.id), Some(89));
        assert_eq!(own_window(&all, 501, APP).map(|w| w.id), None);
    }

    #[test]
    fn the_place_of_a_tiled_window_names_workspace_column_row_and_size() {
        let mut own = window(89, 500, 3, 2, 2);
        own["is_focused"] = json!(true);
        let all = windows(vec![
            own,
            window(90, 600, 3, 2, 1),
            window(91, 601, 3, 2, 3),
            window(92, 602, 3, 1, 1),
            // Same column number on another workspace: not a column mate.
            window(93, 603, 7, 2, 1),
        ]);
        let place = niri_place(own_window(&all, 500, APP).unwrap(), &all, &workspaces());
        assert_eq!(
            place,
            NiriPlace {
                workspace_id: Some(3),
                workspace_name: None,
                workspace_idx: Some(2),
                output: Some("eDP-1".into()),
                floating: false,
                floating_pos: None,
                column: Some(2),
                row: Some(2),
                column_len: 3,
                width: 1472,
                height: 941,
                focused: true,
            }
        );
    }

    #[test]
    fn the_place_of_a_floating_window_carries_its_position() {
        let mut own = window(89, 500, 7, 1, 1);
        own["is_floating"] = json!(true);
        own["layout"]["pos_in_scrolling_layout"] = json!(null);
        own["layout"]["tile_pos_in_workspace_view"] = json!([120.0, 80.5]);
        let all = windows(vec![own]);
        let place = niri_place(&all[0], &all, &workspaces());
        assert!(place.floating);
        assert_eq!(place.floating_pos, Some((120.0, 80.5)));
        assert_eq!(place.column, None);
        assert_eq!(place.workspace_name.as_deref(), Some("dev"));
        assert_eq!(place.output.as_deref(), Some("DP-2"));
        assert_eq!(place.column_len, 1);
    }

    #[test]
    fn a_place_round_trips_through_the_handoff() {
        let all = windows(vec![window(89, 500, 3, 2, 1)]);
        let place = niri_place(&all[0], &all, &workspaces());
        let mut with_niri = handoff(500);
        with_niri.niri = Some(place);
        let path = handoff_path(&tmp_dir("niri"));
        write_handoff(&path, &with_niri).unwrap();
        assert_eq!(take_handoff(&path, 500), Some(with_niri));
    }

    // --- niri: the plan -----------------------------------------------------

    fn tiled_place() -> NiriPlace {
        NiriPlace {
            workspace_id: Some(3),
            workspace_name: None,
            workspace_idx: Some(2),
            output: Some("eDP-1".into()),
            floating: false,
            floating_pos: None,
            column: Some(2),
            row: Some(1),
            column_len: 1,
            width: 1472,
            height: 941,
            focused: true,
        }
    }

    /// The new window: id 120, wherever niri opened it.
    fn fresh(workspace: u64) -> NiriWindow {
        windows(vec![window(120, 500, workspace, 5, 1)]).remove(0)
    }

    #[test]
    fn a_focused_tiled_window_goes_back_to_its_width_and_column() {
        // Opened on its old workspace already: no workspace move.
        assert_eq!(
            niri_plan(&tiled_place(), &fresh(3), &workspaces()),
            vec![
                json!({"SetWindowWidth": {"id": 120, "change": {"SetFixed": 1472}}}),
                json!({"FocusWindow": {"id": 120}}),
                json!({"MoveColumnToIndex": {"index": 2}}),
            ]
        );
    }

    #[test]
    fn a_window_opened_elsewhere_is_moved_to_its_workspace_by_id_first() {
        let plan = niri_plan(&tiled_place(), &fresh(7), &workspaces());
        assert_eq!(
            plan[0],
            json!({"MoveWindowToWorkspace": {
                "window_id": 120, "reference": {"Id": 3}, "focus": true
            }})
        );
        assert_eq!(plan.len(), 4);
    }

    #[test]
    fn an_unfocused_window_is_moved_without_taking_focus_or_its_column() {
        let mut place = tiled_place();
        place.focused = false;
        assert_eq!(
            niri_plan(&place, &fresh(7), &workspaces()),
            vec![
                json!({"MoveWindowToWorkspace": {
                    "window_id": 120, "reference": {"Id": 3}, "focus": false
                }}),
                json!({"SetWindowWidth": {"id": 120, "change": {"SetFixed": 1472}}}),
            ]
        );
    }

    #[test]
    fn a_workspace_that_is_gone_is_found_by_name_then_by_output_and_index() {
        // niri drops an empty unnamed workspace, so the old id may be gone.
        let mut named = tiled_place();
        named.workspace_id = Some(99);
        named.workspace_name = Some("dev".into());
        named.focused = false;
        assert_eq!(
            niri_plan(&named, &fresh(3), &workspaces())[0],
            json!({"MoveWindowToWorkspace": {
                "window_id": 120, "reference": {"Name": "dev"}, "focus": false
            }})
        );

        let mut unnamed = tiled_place();
        unnamed.workspace_id = Some(99);
        unnamed.output = Some("DP-2".into());
        unnamed.focused = false;
        let plan = niri_plan(&unnamed, &fresh(3), &workspaces());
        assert_eq!(
            plan[..2],
            [
                json!({"MoveWindowToMonitor": {"id": 120, "output": "DP-2"}}),
                json!({"MoveWindowToWorkspace": {
                    "window_id": 120, "reference": {"Index": 2}, "focus": false
                }}),
            ]
        );
    }

    #[test]
    fn a_gone_workspace_on_the_windows_own_output_needs_no_monitor_move() {
        let mut place = tiled_place();
        place.workspace_id = Some(99);
        place.focused = false;
        // The fresh window sits on workspace 3, which is on eDP-1 already.
        assert_eq!(
            niri_plan(&place, &fresh(3), &workspaces())[0],
            json!({"MoveWindowToWorkspace": {
                "window_id": 120, "reference": {"Index": 2}, "focus": false
            }})
        );
    }

    #[test]
    fn a_floating_window_floats_again_at_its_position_and_size() {
        let mut place = tiled_place();
        place.floating = true;
        place.floating_pos = Some((120.0, 80.5));
        place.column = None;
        place.row = None;
        assert_eq!(
            niri_plan(&place, &fresh(3), &workspaces()),
            vec![
                json!({"MoveWindowToFloating": {"id": 120}}),
                json!({"MoveFloatingWindow": {
                    "id": 120, "x": {"SetFixed": 120.0}, "y": {"SetFixed": 80.5}
                }}),
                json!({"SetWindowWidth": {"id": 120, "change": {"SetFixed": 1472}}}),
                json!({"SetWindowHeight": {"id": 120, "change": {"SetFixed": 941}}}),
            ]
        );
    }

    #[test]
    fn a_window_that_opened_floating_but_was_tiled_is_tiled_again() {
        let mut opened = window(120, 500, 3, 1, 1);
        opened["is_floating"] = json!(true);
        let opened = windows(vec![opened]).remove(0);
        assert_eq!(
            niri_plan(&tiled_place(), &opened, &workspaces())[0],
            json!({"MoveWindowToTiling": {"id": 120}})
        );
    }

    #[test]
    fn a_window_from_a_shared_column_rejoins_it_at_its_row() {
        // Was row 2 of 3 in column 2. Once it is column 2 again, its old
        // mates are column 3: join them (at the bottom, row 3) and climb.
        let mut place = tiled_place();
        place.row = Some(2);
        place.column_len = 3;
        assert_eq!(
            niri_plan(&place, &fresh(3), &workspaces()),
            vec![
                json!({"SetWindowWidth": {"id": 120, "change": {"SetFixed": 1472}}}),
                json!({"FocusWindow": {"id": 120}}),
                json!({"MoveColumnToIndex": {"index": 2}}),
                json!({"ConsumeOrExpelWindowRight": {"id": 120}}),
                json!({"MoveWindowUp": {}}),
                json!({"SetWindowHeight": {"id": 120, "change": {"SetFixed": 941}}}),
            ]
        );
    }

    #[test]
    fn requests_are_one_json_line_and_replies_are_checked() {
        assert_eq!(windows_request(), "\"Windows\"\n");
        assert_eq!(workspaces_request(), "\"Workspaces\"\n");
        assert_eq!(
            action_request(&json!({"FocusWindow": {"id": 120}})),
            "{\"Action\":{\"FocusWindow\":{\"id\":120}}}\n"
        );
        assert_eq!(check_handled(r#"{"Ok":"Handled"}"#), Ok(()));
        assert!(check_handled(r#"{"Err":"no such window"}"#).is_err());
        assert!(check_handled("").is_err());
    }
}
