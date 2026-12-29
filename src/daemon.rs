use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::bencode::NreplClient;
use crate::deps_edn::{ProjectConfig, jvm_boot_flags};
use crate::ns_graph::{DefInfo, ProjectNsGraph};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredDef {
    pub kind: String,
    pub name: String,
    pub fingerprint: String,
}

impl From<&DefInfo> for StoredDef {
    fn from(d: &DefInfo) -> Self {
        Self {
            kind: d.kind.clone(),
            name: d.name.clone(),
            fingerprint: d.fingerprint.clone(),
        }
    }
}

impl From<&StoredDef> for DefInfo {
    fn from(d: &StoredDef) -> Self {
        Self {
            kind: d.kind.clone(),
            name: d.name.clone(),
            fingerprint: d.fingerprint.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedSessionState {
    pub project_dir: String,
    pub pid: u32,
    /// OS process start-time token captured at spawn to prevent signaling a reused PID.
    #[serde(default)]
    pub pid_start_time: Option<String>,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    pub aliases: Vec<String>,
    pub manifest_hash: String,
    pub started_at_ms: u64,
    pub last_used_ms: u64,
    pub idle_ttl_sec: u64,
    pub log_path: String,
    pub touch_path: String,
    #[serde(default)]
    pub ast_snapshots: BTreeMap<String, BTreeMap<String, StoredDef>>,
    /// `git rev-parse HEAD` at the last successful workspace sync.
    #[serde(default)]
    pub git_head: Option<String>,
    /// Normalized relative source path -> SHA-256 hex of its contents at the last successful
    /// workspace sync. Empty until the first command syncs a freshly spawned daemon.
    #[serde(default)]
    pub file_hashes: BTreeMap<String, String>,
    /// Files whose failed reload may have changed JVM vars even if their bytes are restored.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub pending_reload: BTreeSet<String>,
    /// Loaded test namespaces whose source changed while other tests ran: their reload (and AST
    /// snapshot advance) is deferred until a command runs them or a namespace requiring them.
    #[serde(default)]
    pub dirty_test_ns: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SessionSummary {
    pub kind: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    pub pid: Option<u32>,
    pub aliases: Vec<String>,
    pub cold_started: bool,
    pub startup_ms: u64,
    pub project_dir: String,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn verify_private_dir(path: &Path, require_strict_0700: bool) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("failed to stat runtime dir {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "refusing runtime dir {}: not a real directory",
            path.display()
        ));
    }
    let uid = unsafe { libc::getuid() };
    if meta.uid() != uid {
        return Err(format!(
            "refusing runtime dir {}: owned by uid {}, expected {uid}",
            path.display(),
            meta.uid()
        ));
    }
    let mode = meta.mode() & 0o777;
    if require_strict_0700 {
        if mode != 0o700 {
            return Err(format!(
                "refusing runtime dir {}: mode {:04o}, expected 0700",
                path.display(),
                mode
            ));
        }
    } else if mode & 0o022 != 0 {
        return Err(format!(
            "refusing runtime dir {}: group/world-writable mode {:04o}",
            path.display(),
            mode
        ));
    }
    Ok(())
}

fn ensure_private_dir(path: &Path, require_strict_0700: bool) -> Result<(), String> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(format!(
                "failed to create runtime dir {}: {e}",
                path.display()
            ));
        }
    }
    verify_private_dir(path, require_strict_0700)
}

pub(crate) fn read_to_string_nofollow(path: &Path) -> std::io::Result<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let mut out = String::new();
    file.read_to_string(&mut out)?;
    Ok(out)
}

/// Atomically write `bytes` to `path` with mode `0600` using a unique `create_new` temporary file
/// in the same directory and `fs::rename`.
pub(crate) fn atomic_write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to overwrite symlink",
        ));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let base = path.file_name().and_then(|s| s.to_str()).unwrap_or("state");
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{base}.{pid}.{seq}.tmp"));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&tmp_path)?;
    let res = file
        .write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| fs::rename(&tmp_path, path));
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

pub fn runtime_dir() -> Result<PathBuf, String> {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        let base = PathBuf::from(xdg);
        if !base.exists() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&base)
                .map_err(|e| format!("failed to create runtime dir {}: {e}", base.display()))?;
        }
        verify_private_dir(&base, false)?;
        let dir = base.join("cljember");
        ensure_private_dir(&dir, false)?;
        Ok(dir)
    } else {
        let uid = unsafe { libc::getuid() };
        let base = PathBuf::from(format!("/tmp/cljember-runtime-{uid}"));
        ensure_private_dir(&base, true)?;
        let dir = base.join("cljember");
        ensure_private_dir(&dir, true)?;
        Ok(dir)
    }
}

pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn project_hash(project_dir: &Path) -> Result<(PathBuf, String), String> {
    let canon = fs::canonicalize(project_dir)
        .map_err(|e| format!("failed to canonicalize {}: {e}", project_dir.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(canon.to_string_lossy().as_bytes());
    let hex = hex_digest(&hasher.finalize());
    Ok((canon, hex[..16].to_string()))
}

fn hash_bytes_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn hash_optional_file(hasher: &mut Sha256, label: &str, path: &Path) {
    hash_bytes_prefixed(hasher, label.as_bytes());
    if path.is_file()
        && let Ok(bytes) = fs::read(path)
    {
        hasher.update([1]);
        hash_bytes_prefixed(hasher, &bytes);
    } else {
        hasher.update([0]);
    }
}

pub fn compute_manifest_hash(project_dir: &Path, config: &ProjectConfig) -> String {
    let mut hasher = Sha256::new();
    for rel in [
        "deps.edn",
        "project.clj",
        "bb.edn",
        "tests.edn",
        ".cljember.edn",
    ] {
        hash_optional_file(&mut hasher, rel, &project_dir.join(rel));
    }
    hasher.update((config.local_roots.len() as u64).to_le_bytes());
    for root in &config.local_roots {
        let manifest = project_dir.join(root).join("deps.edn");
        hash_optional_file(&mut hasher, root, &manifest);
    }
    hasher.update((config.aliases.len() as u64).to_le_bytes());
    for a in &config.aliases {
        hash_bytes_prefixed(&mut hasher, a.as_bytes());
    }
    hasher.update((config.extra_env.len() as u64).to_le_bytes());
    for (k, v) in &config.extra_env {
        hash_bytes_prefixed(&mut hasher, k.as_bytes());
        hash_bytes_prefixed(&mut hasher, v.as_bytes());
    }
    let boot_flags = jvm_boot_flags();
    hasher.update((boot_flags.len() as u64).to_le_bytes());
    for flag in &boot_flags {
        hash_bytes_prefixed(&mut hasher, flag.as_bytes());
    }
    if let Ok(clj_cfg) = std::env::var("CLJ_CONFIG")
        && !clj_cfg.is_empty()
    {
        hasher.update([1]);
        hash_optional_file(
            &mut hasher,
            "CLJ_CONFIG",
            &Path::new(&clj_cfg).join("deps.edn"),
        );
    } else {
        hasher.update([0]);
    }
    hex_digest(&hasher.finalize())
}

/// `git rev-parse HEAD`, or `None` outside a git repository or before the first commit.
pub fn current_git_head(project_dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .current_dir(project_dir)
        .args(["rev-parse", "--verify", "-q", "HEAD"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!head.is_empty()).then_some(head)
}

/// SHA-256 of every `.clj`/`.cljc` source file in the namespace graph, keyed by the
/// normalized relative path used in `graph.ns_by_rel_path`.
pub fn compute_workspace_file_hashes(
    project_dir: &Path,
    graph: &ProjectNsGraph,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for rel in graph.ns_by_rel_path.keys() {
        if let Ok(bytes) = fs::read(project_dir.join(rel)) {
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            out.insert(rel.clone(), hex_digest(&hasher.finalize()));
        }
    }
    out
}

/// Difference between the source tree recorded at the last sync and the current one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeSyncDiff {
    /// Added or modified source files (relative paths).
    pub changed_files: Vec<String>,
    /// Source files present at the last sync but gone now.
    pub deleted_files: Vec<String>,
    pub head_changed: bool,
    /// A hash-changed namespace modified a `defprotocol` / `deftype` / `defrecord`.
    pub protocol_or_type_changed: bool,
}

/// Compare file hashes from the last sync with the current tree. An empty `prev` means the
/// session never synced, so it yields an empty diff. `protocol_or_type_changed` is left `false`
/// for the caller to fill in from AST snapshots.
pub fn diff_workspace_hashes(
    prev: &BTreeMap<String, String>,
    curr: &BTreeMap<String, String>,
    prev_head: Option<&str>,
    curr_head: Option<&str>,
) -> TreeSyncDiff {
    if prev.is_empty() {
        return TreeSyncDiff::default();
    }
    let changed_files = curr
        .iter()
        .filter(|(path, hash)| prev.get(*path) != Some(*hash))
        .map(|(path, _)| path.clone())
        .collect();
    let deleted_files = prev
        .keys()
        .filter(|path| !curr.contains_key(*path))
        .cloned()
        .collect();
    TreeSyncDiff {
        changed_files,
        deleted_files,
        head_changed: prev_head != curr_head,
        protocol_or_type_changed: false,
    }
}

/// Default number of files changed together with a `git HEAD` move that indicates a source-tree
/// switch rather than an edit (`.cljember.edn` `:recycle-threshold` overrides it).
pub const BULK_TREE_CHANGE_THRESHOLD: usize = 10;

/// Decide whether the warm JVM must be replaced instead of incrementally reloaded.
/// Every rule requires a `git HEAD` move: identical bytes (e.g. `git commit` of already-tested
/// edits) and bulk edits on an unchanged HEAD (e.g. a formatter run) never recycle.
/// `bulk_threshold` of `0` disables the bulk rule.
pub fn should_recycle_on_tree_change(diff: &TreeSyncDiff, bulk_threshold: usize) -> Option<String> {
    let touched = diff.changed_files.len() + diff.deleted_files.len();
    if touched == 0 {
        return None;
    }
    if diff.head_changed && bulk_threshold > 0 && touched >= bulk_threshold {
        return Some(format!(
            "git HEAD moved and {touched} source files changed since the last sync (branch switch, rebase, or pull)"
        ));
    }
    if diff.head_changed && !diff.deleted_files.is_empty() {
        return Some(format!(
            "git HEAD moved and removed source file(s): {}",
            diff.deleted_files.join(", ")
        ));
    }
    if diff.head_changed && diff.protocol_or_type_changed {
        return Some("git HEAD moved and changed a defprotocol/deftype/defrecord".to_string());
    }
    None
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // A container init may leave exited JVMs unreaped. kill(pid, 0) still
    // succeeds for zombies, which cannot serve or own a live socket.
    #[cfg(target_os = "linux")]
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
        && let Some((_, rest)) = stat.rsplit_once(')')
        && rest.trim_start().starts_with('Z')
    {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error();
    err.raw_os_error() == Some(libc::EPERM)
}

#[cfg(target_os = "linux")]
pub fn process_start_time(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    // After `(comm)`, fields begin at index 0 = field 3 (`state`); field 22 (`starttime`) is index 19.
    after_comm
        .split_whitespace()
        .nth(19)
        .map(ToString::to_string)
}

#[cfg(not(target_os = "linux"))]
pub fn process_start_time(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn process_start_time_with_retry(pid: u32) -> Option<String> {
    for attempt in 0..5 {
        if let Some(st) = process_start_time(pid) {
            return Some(st);
        }
        if !is_pid_alive(pid) {
            return None;
        }
        if attempt < 4 {
            thread::sleep(Duration::from_millis(10));
        }
    }
    None
}

pub fn is_managed_daemon_alive_with(
    st: &ManagedSessionState,
    mut start_time_fn: impl FnMut(u32) -> Option<String>,
    mut probe_fn: impl FnMut(u16) -> bool,
) -> bool {
    if !is_pid_alive(st.pid) {
        return false;
    }
    match (st.pid_start_time.as_deref(), start_time_fn(st.pid)) {
        (Some(expected), Some(actual)) => actual == expected,
        (None, _) | (Some(_), None) => {
            if st.port > 0 {
                probe_fn(st.port)
            } else {
                Path::new(&st.log_path).is_file()
            }
        }
    }
}

pub fn is_managed_daemon_alive(st: &ManagedSessionState) -> bool {
    is_managed_daemon_alive_with(st, process_start_time_with_retry, |port| {
        probe_nrepl(port, Duration::from_millis(500))
    })
}

pub fn kill_pid(pid: u32) {
    if !is_pid_alive(pid) {
        return;
    }
    let pgid = -(pid as libc::pid_t);
    unsafe {
        libc::kill(pgid, libc::SIGTERM);
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    unsafe {
        libc::kill(pgid, libc::SIGKILL);
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

fn probe_nrepl(port: u16, timeout: Duration) -> bool {
    let Ok(mut client) = NreplClient::connect(port, timeout) else {
        return false;
    };
    client.describe().is_ok()
}

fn hydrate_state_paths(rdir: &Path, hash: &str, st: &mut ManagedSessionState) {
    if st.socket.is_some() {
        st.socket = Some(rdir.join(format!("{hash}.sock")));
    }
    st.log_path = rdir
        .join(format!("{hash}.log"))
        .to_string_lossy()
        .into_owned();
    st.touch_path = rdir
        .join(format!("{hash}.touch"))
        .to_string_lossy()
        .into_owned();
}

pub fn load_state(project_dir: &Path) -> Result<(PathBuf, Option<ManagedSessionState>), String> {
    let (_, hash) = project_hash(project_dir)?;
    let rdir = runtime_dir()?;
    let state_path = rdir.join(format!("{hash}.json"));
    let mut last_err = String::new();
    for attempt in 0..5 {
        match read_to_string_nofollow(&state_path) {
            Ok(text) => match serde_json::from_str::<ManagedSessionState>(&text) {
                Ok(mut st) => {
                    hydrate_state_paths(&rdir, &hash, &mut st);
                    return Ok((state_path, Some(st)));
                }
                Err(e) => {
                    last_err = format!(
                        "failed to parse session state {}: {e}",
                        state_path.display()
                    );
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((state_path, None));
            }
            Err(e) => {
                return Err(format!("failed to read {}: {e}", state_path.display()));
            }
        }
        if attempt < 4 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    Err(last_err)
}

pub fn save_state(state_path: &Path, state: &ManagedSessionState) -> Result<(), String> {
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| format!("failed to serialize session state: {e}"))?;
    atomic_write_private(state_path, json.as_bytes())
        .map_err(|e| format!("failed to write {}: {e}", state_path.display()))
}

/// Save `state` under the project lock only if `{hash}.json` still belongs to the same live PID,
/// preventing a completed command from resurrecting or overwriting a stopped/replaced session.
pub fn save_state_if_current(
    project_dir: &Path,
    state_path: &Path,
    state: &ManagedSessionState,
) -> Result<bool, String> {
    let (_, hash) = project_hash(project_dir)?;
    let rdir = runtime_dir()?;
    let _lock = lock_project(&rdir, &hash)?;
    let Some(curr) = load_state(project_dir)?.1 else {
        return Ok(false);
    };
    if curr.pid != state.pid || !is_managed_daemon_alive(state) {
        return Ok(false);
    }
    touch_activity(&state.touch_path);
    save_state(state_path, state)?;
    Ok(true)
}

pub fn touch_activity(touch_path: &str) {
    let _ = atomic_write_private(Path::new(touch_path), now_ms().to_string().as_bytes());
}

/// Exclusive per-project advisory lock (`flock`) serializing the check-and-spawn critical
/// section so concurrent `warm-up` / `run-changed` invocations never boot duplicate JVMs.
struct ProjectLock {
    _file: File,
}

/// Exclusive per-project command-execution lock (`{hash}.exec.lock`) serializing workspace sync,
/// reload, test/eval execution, state update, and `stop-session` against a managed daemon.
pub struct ProjectExecLock {
    _file: File,
}

fn open_flock(lock_path: &Path) -> Result<File, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    for _ in 0..8 {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(lock_path)
            .map_err(|e| format!("failed to open lock {}: {e}", lock_path.display()))?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(format!(
                "failed to lock {}: {}",
                lock_path.display(),
                std::io::Error::last_os_error()
            ));
        }
        let fd_meta = file
            .metadata()
            .map_err(|e| format!("failed to stat locked fd {}: {e}", lock_path.display()))?;
        if let Ok(path_meta) = fs::symlink_metadata(lock_path)
            && fd_meta.dev() == path_meta.dev()
            && fd_meta.ino() == path_meta.ino()
        {
            return Ok(file);
        }
    }
    Err(format!(
        "failed to acquire stable lock {}",
        lock_path.display()
    ))
}

fn lock_project(rdir: &Path, hash: &str) -> Result<ProjectLock, String> {
    let lock_path = rdir.join(format!("{hash}.lock"));
    Ok(ProjectLock {
        _file: open_flock(&lock_path)?,
    })
}

pub fn lock_project_exec(project_dir: &Path) -> Result<ProjectExecLock, String> {
    let (_, hash) = project_hash(project_dir)?;
    let rdir = runtime_dir()?;
    lock_project_exec_in(&rdir, &hash)
}

fn lock_project_exec_in(rdir: &Path, hash: &str) -> Result<ProjectExecLock, String> {
    let lock_path = rdir.join(format!("{hash}.exec.lock"));
    Ok(ProjectExecLock {
        _file: open_flock(&lock_path)?,
    })
}

// Called under the project lock. Refuse to unlink anything except a refused
// socket in the private runtime directory, even if the state file is missing.
fn remove_stale_socket(path: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_socket() {
        return Err(Error::new(ErrorKind::AlreadyExists, "not a socket"));
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Err(Error::new(ErrorKind::AddrInUse, "socket is active")),
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
            let current = fs::symlink_metadata(path)?;
            if (current.dev(), current.ino()) != (meta.dev(), meta.ino()) {
                return Err(Error::other("socket replaced"));
            }
            fs::remove_file(path)
        }
        Err(e) => Err(e),
    }
}

fn socket_ready(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket() && m.mode() & 0o777 == 0o600)
        && NreplClient::connect_unix(path, Duration::from_secs(2))
            .and_then(|mut c| c.describe())
            .is_ok()
}

/// Remove runtime files associated with `hash` once the managed daemon is confirmed stopped.
fn cleanup_project_runtime_files(rdir: &Path, hash: &str, remove_locks: bool) {
    let _ = remove_stale_socket(&rdir.join(format!("{hash}.sock")));
    for suffix in ["json", "touch", "log", "context.txt"] {
        let _ = fs::remove_file(rdir.join(format!("{hash}.{suffix}")));
    }
    let graph_prefix = format!("{hash}.graph-v");
    let tmp_prefix = format!(".{hash}.");
    if let Ok(entries) = fs::read_dir(rdir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && (name.starts_with(&graph_prefix)
                    || (name.starts_with(&tmp_prefix) && name.ends_with(".tmp")))
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    if remove_locks {
        let _ = fs::remove_file(rdir.join(format!("{hash}.exec.lock")));
        let _ = fs::remove_file(rdir.join(format!("{hash}.lock")));
    }
}

/// Extract the nREPL port announced by the managed daemon boot expression.
pub fn parse_port_from_log(content: &str) -> Option<u16> {
    for line in content.lines() {
        let line = line.trim();
        let rest = if let Some(rest) = line.strip_prefix("nREPL server started on port ") {
            rest
        } else if let Some(rest) = line.strip_prefix("CLJEMBER_NREPL_PORT=") {
            rest
        } else {
            continue;
        };
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(p) = digits.parse::<u16>()
            && p > 0
        {
            return Some(p);
        }
    }
    None
}

fn read_log_head_and_tail_for_port(path: &Path) -> Option<u16> {
    const HEAD_CAP: usize = 64 * 1024;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let mut head = Vec::with_capacity(4096);
    (&mut file)
        .take(HEAD_CAP as u64)
        .read_to_end(&mut head)
        .ok()?;
    if let Some(p) = parse_port_from_log(&String::from_utf8_lossy(&head)) {
        return Some(p);
    }
    let tail = read_log_tail(path, 16 * 1024);
    parse_port_from_log(&tail)
}

/// Wait for a reachable UNIX socket or the TCP port announced in the log.
fn wait_for_daemon_endpoint(
    pid: u32,
    log_path: &Path,
    socket: Option<&Path>,
    mut child: Option<&mut Child>,
    timeout: Duration,
) -> Result<u16, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(c) = child.as_deref_mut() {
            if let Ok(Some(status)) = c.try_wait() {
                let log_tail = read_log_tail(log_path, 2000);
                return Err(format!(
                    "managed nREPL daemon exited early ({status}). Log:\n{log_tail}"
                ));
            }
        } else if !is_pid_alive(pid) {
            let log_tail = read_log_tail(log_path, 2000);
            return Err(format!(
                "managed nREPL daemon (pid {pid}) exited while booting. Log:\n{log_tail}"
            ));
        }
        if let Some(path) = socket {
            if socket_ready(path) {
                return Ok(0);
            }
        } else if let Some(p) = read_log_head_and_tail_for_port(log_path)
            && probe_nrepl(p, Duration::from_secs(2))
        {
            return Ok(p);
        }
        if Instant::now() >= deadline {
            let log_tail = read_log_tail(log_path, 2000);
            return Err(format!(
                "timed out waiting for managed nREPL daemon to start after {}s. Log:\n{log_tail}",
                timeout.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Verdict on the project's `.nrepl-port` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DotNreplPort {
    /// No file, an unparsable port, or nothing listening on it.
    Absent,
    /// A JVM Clojure nREPL whose working directory is this project.
    Accepted(u16),
    /// A reachable nREPL that must not be shared, with the reason.
    Rejected { port: u16, reason: String },
}

/// Inspect `<project>/.nrepl-port`. The server is accepted only when `describe` reports the
/// `eval` op plus `clojure` and `java` versions (ruling out Babashka, shadow-cljs, and other
/// runtimes) and `(System/getProperty "user.dir")` canonicalizes to the project root.
pub fn inspect_dot_nrepl_port(canon: &Path) -> DotNreplPort {
    let dot_port = canon.join(".nrepl-port");
    let Some(port) = fs::read_to_string(&dot_port)
        .ok()
        .and_then(|txt| txt.trim().parse::<u16>().ok())
        .filter(|p| *p > 0)
    else {
        return DotNreplPort::Absent;
    };
    let Ok(mut client) = NreplClient::connect(port, Duration::from_secs(2)) else {
        return DotNreplPort::Absent;
    };
    let Ok(desc) = client.describe() else {
        return DotNreplPort::Absent;
    };
    let dict = desc.as_dict();
    let has_eval = dict
        .and_then(|d| d.get("ops"))
        .and_then(|ops| ops.as_dict())
        .is_some_and(|ops| ops.contains_key("eval"));
    let versions = dict
        .and_then(|d| d.get("versions"))
        .and_then(|v| v.as_dict());
    let is_jvm_clojure =
        versions.is_some_and(|v| v.contains_key("clojure") && v.contains_key("java"));
    if !has_eval || !is_jvm_clojure {
        return DotNreplPort::Rejected {
            port,
            reason: "it is not a JVM Clojure nREPL (no `eval` op or no `clojure`/`java` versions; \
                     Babashka, shadow-cljs, or another runtime)"
                .to_string(),
        };
    }
    let user_dir = client
        .eval("(System/getProperty \"user.dir\")", None, 8192)
        .ok()
        .and_then(|resp| resp.values.last().cloned())
        .map(|v| crate::runner::unquote_clojure_string(&v));
    match user_dir {
        Some(dir) if fs::canonicalize(&dir).is_ok_and(|d| d == canon) => {
            DotNreplPort::Accepted(port)
        }
        Some(dir) => DotNreplPort::Rejected {
            port,
            reason: format!("its JVM working directory `{dir}` is not this project"),
        },
        None => DotNreplPort::Rejected {
            port,
            reason: "its JVM working directory could not be read".to_string(),
        },
    }
}

fn dot_nrepl_port_warning(port: u16, reason: &str) -> String {
    format!(
        "Ignored .nrepl-port (port {port}): {reason}. Using the managed cljember session; pass --port {port} to attach to it anyway."
    )
}

/// Background preload started right after the nREPL port is announced: `clojure.test` plus
/// the given hub namespaces, in a `future` bound to `user/__cljember-preload` (awaited by the
/// runner before any reload so the two never race).
pub fn preload_expr(namespaces: &[String]) -> String {
    let syms: Vec<&str> = namespaces
        .iter()
        .map(String::as_str)
        .filter(|ns| {
            !ns.is_empty()
                && ns.chars().all(|c| {
                    c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | '*' | '+' | '!' | '?')
                })
        })
        .collect();
    format!(
        "(defonce __cljember-preload (future (try (require 'clojure.test) (doseq [s '[{}]] (try (require s) (catch Throwable _))) (catch Throwable _))))",
        syms.join(" ")
    )
}

/// Spawn the detached managed nREPL daemon and persist a `port: 0` (booting) state so that
/// concurrent invocations attach to it instead of booting a second JVM.
fn spawn_daemon(
    canon: &Path,
    hash: &str,
    rdir: &Path,
    state_path: &Path,
    config: &ProjectConfig,
    manifest_hash: String,
    idle_ttl_sec: u64,
) -> Result<(Child, ManagedSessionState), String> {
    let log_path = rdir.join(format!("{hash}.log"));
    let touch_path = rdir.join(format!("{hash}.touch"));
    touch_activity(&touch_path.to_string_lossy());

    let touch_escaped = touch_path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let state_escaped = state_path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let log_escaped = log_path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let ttl_ms = idle_ttl_sec.saturating_mul(1000);
    let preload = preload_expr(&crate::code_intel::hub_namespaces(canon, config, 2));
    let socket = config
        .unix_socket
        .then(|| rdir.join(format!("{hash}.sock")));
    let (bind, announce) = if let Some(path) = &socket {
        remove_stale_socket(path).map_err(|e| format!("cannot prepare {}: {e}", path.display()))?;
        let name = serde_json::to_string(path).map_err(|e| e.to_string())?;
        (
            format!(":socket {name}"),
            format!(
                r#"(java.nio.file.Files/setPosixFilePermissions (.toPath (java.io.File. {name})) (java.nio.file.attribute.PosixFilePermissions/fromString "rw-------")) (println "nREPL UNIX socket ready")"#
            ),
        )
    } else {
        (
            r#":bind "127.0.0.1" :port 0"#.into(),
            r#"(println (str "nREPL server started on port " (:port s)))"#.into(),
        )
    };
    let boot_expr = format!(
        "(require (quote nrepl.server)) \
         (let [s (nrepl.server/start-server {bind}) \
               tf (java.io.File. \"{touch_escaped}\") \
               sf (java.io.File. \"{state_escaped}\") \
               lf (java.io.File. \"{log_escaped}\") \
               ttl {ttl_ms} \
               sleep-ms (if (pos? ttl) (min 15000 (max 500 (quot ttl 2))) 15000) \
               my-pid (try \
                        (str (clojure.lang.Reflector/invokeInstanceMethod \
                               (clojure.lang.Reflector/invokeStaticMethod \"java.lang.ProcessHandle\" \"current\" (object-array 0)) \
                               \"pid\" (object-array 0))) \
                        (catch Throwable _ \
                          (re-find #\"^\\d+\" (.getName (java.lang.management.ManagementFactory/getRuntimeMXBean)))))] \
           {announce} \
           (flush) \
           (when (.exists tf) (.setLastModified tf (System/currentTimeMillis))) \
           {preload} \
           (loop [missing 0] \
             (Thread/sleep sleep-ms) \
             (let [tf-ok (.exists tf) \
                   sf-ok (.exists sf) \
                   next-missing (if (and tf-ok sf-ok) 0 (inc missing)) \
                   idle-expired (and (pos? ttl) tf-ok (> (- (System/currentTimeMillis) (.lastModified tf)) ttl))] \
               (when (or (>= next-missing 2) idle-expired) \
                 (try (nrepl.server/stop-server s) (catch Throwable _)) \
                 (when (try \
                         (and (.exists sf) \
                              my-pid \
                              (boolean (re-find (re-pattern (str \"\\\"pid\\\"\\\\s*:\\\\s*\" my-pid \"\\\\b\")) \
                                                (slurp sf)))) \
                         (catch Throwable _ false)) \
                   (.delete sf) \
                   (.delete tf) \
                   (.delete lf)) \
                 (System/exit 0)) \
               (recur next-missing))))"
    );

    let main_opts_edn = format!(
        "[\"-e\" {}]",
        serde_json::to_string(&boot_expr).map_err(|e| format!("boot expr encode error: {e}"))?
    );
    let spawn_args = crate::deps_edn::daemon_spawn_args(config, &main_opts_edn)?;

    let log_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&log_path)
        .map_err(|e| format!("failed to create daemon log {}: {e}", log_path.display()))?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| format!("failed to clone daemon log {}: {e}", log_path.display()))?;

    let mut cmd = Command::new("clojure");
    cmd.current_dir(canon)
        .args(&spawn_args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));
    for (k, v) in &config.extra_env {
        cmd.env(k, v);
    }
    let unix = config.unix_socket;
    unsafe {
        cmd.pre_exec(move || {
            if unix {
                libc::umask(0o077);
            }
            libc::setsid();
            Ok(())
        });
    }

    let child = cmd.spawn().map_err(|e| {
        format!(
            "failed to spawn clojure nREPL daemon: {e}\nHint: ensure `clojure` and `java` are installed and on PATH (check with `clojure -Sdescribe`)."
        )
    })?;
    let pid = child.id();
    let pid_start_time = process_start_time_with_retry(pid);

    let state = ManagedSessionState {
        project_dir: canon.to_string_lossy().into_owned(),
        pid,
        pid_start_time,
        port: 0,
        socket,
        aliases: config.aliases.clone(),
        manifest_hash,
        started_at_ms: now_ms(),
        last_used_ms: now_ms(),
        idle_ttl_sec,
        log_path: log_path.to_string_lossy().into_owned(),
        touch_path: touch_path.to_string_lossy().into_owned(),
        ast_snapshots: BTreeMap::new(),
        git_head: None,
        file_hashes: BTreeMap::new(),
        pending_reload: BTreeSet::new(),
        dirty_test_ns: BTreeSet::new(),
    };
    if let Err(e) = save_state(state_path, &state) {
        kill_pid(pid);
        return Err(e);
    }
    Ok((child, state))
}

/// Status of a managed daemon recorded in the runtime state relative to the current manifest.
enum ManagedStatus {
    /// Alive, matching manifest, and reachable on the configured endpoint.
    Ready(ManagedSessionState),
    /// Alive, matching manifest, still booting.
    Booting(ManagedSessionState),
    /// No usable daemon (none recorded, stale, or mismatched; stale ones are killed), plus an
    /// optional warning explaining why a previously running daemon was restarted.
    Absent(Option<String>),
}

fn format_alias_list(aliases: &[String]) -> String {
    if aliases.is_empty() {
        "none".to_string()
    } else {
        aliases
            .iter()
            .map(|a| format!(":{}", a.trim_start_matches(':')))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn classify_managed(
    canon: &Path,
    rdir: &Path,
    hash: &str,
    state_path: &Path,
    config: &ProjectConfig,
    manifest_hash: &str,
    fresh_session: bool,
) -> Result<ManagedStatus, String> {
    let loaded = match load_state(canon) {
        Ok((_, st)) => st,
        Err(_) if fresh_session => {
            cleanup_project_runtime_files(rdir, hash, false);
            return Ok(ManagedStatus::Absent(None));
        }
        Err(e) => return Err(e),
    };
    let Some(st) = loaded else {
        return Ok(ManagedStatus::Absent(None));
    };
    let alive = is_managed_daemon_alive(&st);
    let matching = st.manifest_hash == manifest_hash
        && st.aliases == config.aliases
        && st.socket.is_some() == config.unix_socket;
    if !fresh_session && alive && matching {
        if let Some(path) = &st.socket {
            if socket_ready(path) {
                return Ok(ManagedStatus::Ready(st));
            }
            if !path.exists() || fs::symlink_metadata(path).is_ok_and(|m| m.mode() & 0o777 != 0o600)
            {
                return Ok(ManagedStatus::Booting(st));
            }
        } else if st.port == 0 {
            return Ok(ManagedStatus::Booting(st));
        }
        if st.port > 0 && probe_nrepl(st.port, Duration::from_secs(2)) {
            return Ok(ManagedStatus::Ready(st));
        }
    }
    let restart_warning = if alive && !fresh_session {
        if st.aliases != config.aliases {
            Some(format!(
                "Restarted managed nREPL daemon because active aliases changed from [{}] to [{}].",
                format_alias_list(&st.aliases),
                format_alias_list(&config.aliases)
            ))
        } else if st.manifest_hash != manifest_hash {
            Some(
                "Restarted managed nREPL daemon because project dependency manifest or JVM configuration changed."
                    .to_string(),
            )
        } else {
            None
        }
    } else {
        None
    };
    if alive {
        kill_pid(st.pid);
    }
    let _ = fs::remove_file(state_path);
    let _ = fs::remove_file(&st.touch_path);
    let _ = fs::remove_file(&st.log_path);
    let _ = remove_stale_socket(&rdir.join(format!("{hash}.sock")));
    Ok(ManagedStatus::Absent(restart_warning))
}

pub fn ensure_session(
    project_dir: &Path,
    config: &ProjectConfig,
    port_override: Option<u16>,
    fresh_session: bool,
    idle_ttl_sec: u64,
    startup_timeout: Duration,
) -> Result<(SessionSummary, Option<ManagedSessionState>, PathBuf), String> {
    let mut ignored = Vec::new();
    ensure_session_with_warnings(
        project_dir,
        config,
        port_override,
        fresh_session,
        idle_ttl_sec,
        startup_timeout,
        &mut ignored,
    )
}

pub fn ensure_session_with_warnings(
    project_dir: &Path,
    config: &ProjectConfig,
    port_override: Option<u16>,
    fresh_session: bool,
    idle_ttl_sec: u64,
    startup_timeout: Duration,
    warnings: &mut Vec<String>,
) -> Result<(SessionSummary, Option<ManagedSessionState>, PathBuf), String> {
    let (canon, hash) = project_hash(project_dir)?;
    let rdir = runtime_dir()?;
    let state_path = rdir.join(format!("{hash}.json"));
    let project_dir_str = canon.to_string_lossy().into_owned();

    // 1. Explicit --port
    if let Some(port) = port_override {
        if !probe_nrepl(port, Duration::from_secs(2)) {
            return Err(format!(
                "nREPL on explicit port {port} is not reachable\nHint: omit `--port` to use the managed project daemon, or check `cljember repl list-sessions`."
            ));
        }
        return Ok((
            SessionSummary {
                kind: "external".to_string(),
                port,
                socket: None,
                pid: None,
                aliases: config.aliases.clone(),
                cold_started: false,
                startup_ms: 0,
                project_dir: project_dir_str,
            },
            None,
            state_path,
        ));
    }

    // 2. Existing .nrepl-port in project directory (unless --fresh-session)
    let dot_port = if fresh_session || config.unix_socket {
        DotNreplPort::Absent
    } else {
        inspect_dot_nrepl_port(&canon)
    };
    if let DotNreplPort::Rejected { port, reason } = &dot_port {
        warnings.push(dot_nrepl_port_warning(*port, reason));
    }
    if let DotNreplPort::Accepted(port) = dot_port {
        return Ok((
            SessionSummary {
                kind: "discovered".to_string(),
                port,
                socket: None,
                pid: None,
                aliases: config.aliases.clone(),
                cold_started: false,
                startup_ms: 0,
                project_dir: project_dir_str,
            },
            None,
            state_path,
        ));
    }

    let manifest_hash = compute_manifest_hash(&canon, config);
    let t0 = Instant::now();

    // 3. Under the project lock: reuse a ready daemon, attach to a booting one, or spawn.
    let lock = lock_project(&rdir, &hash)?;
    let (mut child, mut st, cold_started) = match classify_managed(
        &canon,
        &rdir,
        &hash,
        &state_path,
        config,
        &manifest_hash,
        fresh_session,
    )? {
        ManagedStatus::Ready(mut st) => {
            st.last_used_ms = now_ms();
            touch_activity(&st.touch_path);
            let _ = save_state(&state_path, &st);
            drop(lock);
            return Ok((
                SessionSummary {
                    kind: "managed".to_string(),
                    port: st.port,
                    socket: st.socket.clone(),
                    pid: Some(st.pid),
                    aliases: st.aliases.clone(),
                    cold_started: false,
                    startup_ms: 0,
                    project_dir: project_dir_str,
                },
                Some(st),
                state_path,
            ));
        }
        ManagedStatus::Booting(st) => (None, st, false),
        ManagedStatus::Absent(reason) => {
            if let Some(w) = reason {
                warnings.push(w);
            }
            let (child, st) = spawn_daemon(
                &canon,
                &hash,
                &rdir,
                &state_path,
                config,
                manifest_hash,
                idle_ttl_sec,
            )?;
            (Some(child), st, true)
        }
    };
    drop(lock);

    // 4. Wait (outside the lock) for the booting daemon to announce its port, then attach.
    let log_path = PathBuf::from(&st.log_path);
    let port = match wait_for_daemon_endpoint(
        st.pid,
        &log_path,
        st.socket.as_deref(),
        child.as_mut(),
        startup_timeout,
    ) {
        Ok(p) => p,
        Err(e) => {
            let _lock = lock_project(&rdir, &hash)?;
            if is_managed_daemon_alive(&st) {
                kill_pid(st.pid);
            }
            if load_state(&canon)
                .ok()
                .and_then(|(_, cur)| cur)
                .is_some_and(|cur| cur.pid == st.pid)
            {
                let _ = fs::remove_file(&state_path);
                let _ = fs::remove_file(&st.touch_path);
                let _ = remove_stale_socket(&rdir.join(format!("{hash}.sock")));
            }
            return Err(e);
        }
    };

    let _lock = lock_project(&rdir, &hash)?;
    // Verify the booting daemon was not stopped or replaced while we waited for its port.
    let Some(latest) = load_state(&canon)?.1 else {
        return Err("managed nREPL session was stopped while booting".to_string());
    };
    if latest.pid != st.pid || !is_managed_daemon_alive(&latest) {
        return Err("managed nREPL session was replaced while booting".to_string());
    }
    st = latest;
    st.port = port;
    st.last_used_ms = now_ms();
    touch_activity(&st.touch_path);
    save_state(&state_path, &st)?;

    Ok((
        SessionSummary {
            kind: "managed".to_string(),
            port,
            socket: st.socket.clone(),
            pid: Some(st.pid),
            aliases: st.aliases.clone(),
            cold_started,
            startup_ms: t0.elapsed().as_millis() as u64,
            project_dir: project_dir_str,
        },
        Some(st),
        state_path,
    ))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct WarmUpReport {
    pub status: String,
    /// `spawned`, `booting`, `reused`, `discovered`, or (with `--wait`) `ready`.
    pub action: String,
    pub pid: Option<u32>,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    pub log_path: Option<String>,
    pub project_dir: String,
    pub elapsed_ms: u64,
    pub warnings: Vec<String>,
}

/// Ensure a managed nREPL daemon is running or booting for the project.
/// Without `wait`, returns immediately after (at most) spawning the detached JVM.
pub fn warm_up(
    project_dir: &Path,
    config: &ProjectConfig,
    idle_ttl_sec: u64,
    wait: bool,
    startup_timeout: Duration,
) -> Result<WarmUpReport, String> {
    let t0 = Instant::now();
    let mut warnings = Vec::new();
    if wait {
        let (session, state, _) = ensure_session_with_warnings(
            project_dir,
            config,
            None,
            false,
            idle_ttl_sec,
            startup_timeout,
            &mut warnings,
        )?;
        return Ok(WarmUpReport {
            status: "OK".to_string(),
            action: "ready".to_string(),
            pid: session.pid,
            port: session.port,
            socket: session.socket,
            log_path: state.map(|s| s.log_path),
            project_dir: session.project_dir,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            warnings,
        });
    }

    let (canon, hash) = project_hash(project_dir)?;
    let rdir = runtime_dir()?;
    let state_path = rdir.join(format!("{hash}.json"));
    let project_dir_str = canon.to_string_lossy().into_owned();

    match if config.unix_socket {
        DotNreplPort::Absent
    } else {
        inspect_dot_nrepl_port(&canon)
    } {
        DotNreplPort::Accepted(port) => {
            return Ok(WarmUpReport {
                status: "OK".to_string(),
                action: "discovered".to_string(),
                pid: None,
                port,
                socket: None,
                log_path: None,
                project_dir: project_dir_str,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                warnings,
            });
        }
        DotNreplPort::Rejected { port, reason } => {
            warnings.push(dot_nrepl_port_warning(port, &reason));
        }
        DotNreplPort::Absent => {}
    }

    let manifest_hash = compute_manifest_hash(&canon, config);
    let _lock = lock_project(&rdir, &hash)?;
    let (action, st) = match classify_managed(
        &canon,
        &rdir,
        &hash,
        &state_path,
        config,
        &manifest_hash,
        false,
    )? {
        ManagedStatus::Ready(st) => {
            touch_activity(&st.touch_path);
            ("reused", st)
        }
        ManagedStatus::Booting(st) => ("booting", st),
        ManagedStatus::Absent(_) => {
            // The detached daemon (setsid) outlives this process; dropping `Child` neither
            // kills nor waits for it.
            let (_child, st) = spawn_daemon(
                &canon,
                &hash,
                &rdir,
                &state_path,
                config,
                manifest_hash,
                idle_ttl_sec,
            )?;
            ("spawned", st)
        }
    };
    Ok(WarmUpReport {
        status: "OK".to_string(),
        action: action.to_string(),
        pid: Some(st.pid),
        port: st.port,
        socket: st.socket.clone(),
        log_path: Some(st.log_path),
        project_dir: project_dir_str,
        elapsed_ms: t0.elapsed().as_millis() as u64,
        warnings,
    })
}

/// Read at most the trailing `max_bytes` bytes of `path` using `Seek` so large daemon logs are
/// never loaded into memory in full.
pub fn read_log_tail(path: &Path, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let offset = len.saturating_sub(max_bytes as u64);
    if offset > 0 && file.seek(SeekFrom::Start(offset)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity((len - offset).min(max_bytes as u64) as usize);
    if (&mut file)
        .take(max_bytes as u64)
        .read_to_end(&mut buf)
        .is_err()
    {
        return String::new();
    }
    let mut start = 0;
    if offset > 0 {
        while start < buf.len() && start < 4 && (buf[start] & 0b1100_0000) == 0b1000_0000 {
            start += 1;
        }
    }
    String::from_utf8_lossy(&buf[start..]).into_owned()
}

/// Extra per-session diagnostics reported by `repl list-sessions --detail`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SessionDetail {
    pub uptime_sec: u64,
    /// Seconds since the last `cljember` command touched the session.
    pub idle_sec: u64,
    pub idle_ttl_sec: u64,
    /// Source files recorded at the last successful workspace sync.
    pub synced_files: usize,
    pub git_head: Option<String>,
    pub clojure_version: Option<String>,
    pub java_version: Option<String>,
    pub log_path: String,
}

/// One managed session as reported by `repl list-sessions`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ListedSession {
    pub kind: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    pub pid: Option<u32>,
    /// `ready` (answers `describe`), `booting` (no port announced yet), or `unresponsive`
    /// (process alive but the nREPL port does not answer).
    pub status: String,
    pub aliases: Vec<String>,
    pub cold_started: bool,
    pub startup_ms: u64,
    pub project_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<SessionDetail>,
}

fn describe_version(desc: &crate::bencode::Value, key: &str) -> Option<String> {
    desc.as_dict()?
        .get("versions")?
        .as_dict()?
        .get(key)?
        .get_str("version-string")
        .map(str::to_string)
}

fn listed_session(st: ManagedSessionState, detail: bool) -> ListedSession {
    let booting = st.port == 0 && st.socket.as_ref().is_none_or(|p| !p.exists());
    let desc = (!booting)
        .then(|| {
            NreplClient::connect_session(st.port, st.socket.as_deref(), Duration::from_millis(500))
                .ok()
        })
        .flatten()
        .and_then(|mut c| c.describe().ok());
    let status = if booting {
        "booting"
    } else if desc.is_some() {
        "ready"
    } else {
        "unresponsive"
    };
    let now = now_ms();
    let last_touch = read_to_string_nofollow(Path::new(&st.touch_path))
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(st.last_used_ms)
        .max(st.last_used_ms);
    let detail = detail.then(|| SessionDetail {
        uptime_sec: now.saturating_sub(st.started_at_ms) / 1000,
        idle_sec: now.saturating_sub(last_touch) / 1000,
        idle_ttl_sec: st.idle_ttl_sec,
        synced_files: st.file_hashes.len(),
        git_head: st.git_head.clone(),
        clojure_version: desc.as_ref().and_then(|d| describe_version(d, "clojure")),
        java_version: desc.as_ref().and_then(|d| describe_version(d, "java")),
        log_path: st.log_path.clone(),
    });
    ListedSession {
        kind: "managed".to_string(),
        port: st.port,
        socket: st.socket.clone(),
        pid: Some(st.pid),
        status: status.to_string(),
        aliases: st.aliases,
        cold_started: false,
        startup_ms: 0,
        project_dir: st.project_dir,
        detail,
    }
}

/// Live managed sessions with their readiness; state files of dead daemons are pruned.
pub fn list_sessions(detail: bool) -> Result<Vec<ListedSession>, String> {
    let rdir = runtime_dir()?;
    let mut out = Vec::new();
    let entries =
        fs::read_dir(&rdir).map_err(|e| format!("failed to read {}: {e}", rdir.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(hash) = p.file_stem().and_then(|s| s.to_str()).map(str::to_string) else {
            continue;
        };
        if let Ok(txt) = read_to_string_nofollow(&p)
            && let Ok(mut st) = serde_json::from_str::<ManagedSessionState>(&txt)
        {
            hydrate_state_paths(&rdir, &hash, &mut st);
            if is_managed_daemon_alive(&st) {
                out.push(listed_session(st, detail));
            } else if let Ok(_lock) = lock_project(&rdir, &hash) {
                let still_dead = match read_to_string_nofollow(&p)
                    .ok()
                    .and_then(|t| serde_json::from_str::<ManagedSessionState>(&t).ok())
                {
                    Some(mut latest) => {
                        hydrate_state_paths(&rdir, &hash, &mut latest);
                        !is_managed_daemon_alive(&latest)
                    }
                    None => true,
                };
                if still_dead {
                    cleanup_project_runtime_files(&rdir, &hash, true);
                }
            }
        }
    }
    out.sort_by(|a, b| a.project_dir.cmp(&b.project_dir));
    Ok(out)
}

pub fn stop_session(project_dir: &Path) -> Result<bool, String> {
    let (_, hash) = project_hash(project_dir)?;
    let rdir = runtime_dir()?;
    let _exec_lock = lock_project_exec_in(&rdir, &hash)?;
    let _lock = lock_project(&rdir, &hash)?;
    let state_path = rdir.join(format!("{hash}.json"));
    let state_opt = match read_to_string_nofollow(&state_path) {
        Ok(txt) => serde_json::from_str::<ManagedSessionState>(&txt)
            .ok()
            .map(|mut st| {
                hydrate_state_paths(&rdir, &hash, &mut st);
                st
            }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("failed to read {}: {e}", state_path.display())),
    };
    let was_alive = if let Some(st) = &state_opt {
        let alive = is_managed_daemon_alive(st);
        if alive {
            kill_pid(st.pid);
        }
        alive
    } else {
        false
    };
    cleanup_project_runtime_files(&rdir, &hash, true);
    Ok(was_alive)
}

#[cfg(test)]
mod socket_tests {
    use super::*;
    use std::os::unix::{fs::symlink, net::UnixListener};

    #[test]
    fn readiness_requires_private_permissions_and_a_describe_reply() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(!socket_ready(&path));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let server = thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let request =
                crate::bencode::decode_from_reader(&mut std::io::BufReader::new(&client)).unwrap();
            assert_eq!(request.get_str("op"), Some("describe"));
            let mut response = vec![];
            request.encode(&mut response);
            client.write_all(&response).unwrap();
        });
        assert!(socket_ready(&path));
        server.join().unwrap();
    }

    #[test]
    fn cleanup_only_unlinks_stale_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sock");
        remove_stale_socket(&path).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        assert!(remove_stale_socket(&path).is_err());
        assert!(path.exists());
        drop(listener);
        remove_stale_socket(&path).unwrap();
        assert!(!path.exists());
        fs::write(&path, "keep").unwrap();
        assert!(remove_stale_socket(&path).is_err());
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(remove_stale_socket(&link).is_err());
        assert_eq!(fs::read_to_string(link).unwrap(), "keep");
    }
}
