use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::bencode::NreplClient;
use crate::deps_edn::{ProjectConfig, jvm_boot_flags};
use crate::ns_graph::{DefInfo, ProjectNsGraph};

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

fn write_private_nofollow(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)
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

pub fn compute_manifest_hash(project_dir: &Path, config: &ProjectConfig) -> String {
    let mut hasher = Sha256::new();
    for rel in ["deps.edn", "tests.edn", ".cljember.edn"] {
        let p = project_dir.join(rel);
        hasher.update(rel.as_bytes());
        if let Ok(bytes) = fs::read(&p) {
            hasher.update(&bytes);
        }
    }
    for root in &config.local_roots {
        let manifest = project_dir.join(root).join("deps.edn");
        hasher.update((root.len() as u64).to_le_bytes());
        hasher.update(root.as_bytes());
        if manifest.is_file()
            && let Ok(bytes) = fs::read(&manifest)
        {
            hasher.update([1]);
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(&bytes);
        } else {
            hasher.update([0]);
        }
    }
    for a in &config.aliases {
        hasher.update(a.as_bytes());
        hasher.update(b"|");
    }
    for (k, v) in &config.extra_env {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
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

/// Files changed at once that indicate a source-tree switch rather than an edit.
pub const BULK_TREE_CHANGE_THRESHOLD: usize = 10;

/// Decide whether the warm JVM must be replaced instead of incrementally reloaded.
/// Identical bytes (e.g. `git commit` of already-tested edits) never recycle.
pub fn should_recycle_on_tree_change(diff: &TreeSyncDiff) -> Option<String> {
    let touched = diff.changed_files.len() + diff.deleted_files.len();
    if touched == 0 {
        return None;
    }
    if touched >= BULK_TREE_CHANGE_THRESHOLD {
        return Some(format!(
            "{touched} source files changed since the last sync (branch switch, rebase, or pull)"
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

pub fn is_managed_daemon_alive(st: &ManagedSessionState) -> bool {
    if !is_pid_alive(st.pid) {
        return false;
    }
    let Some(expected) = st.pid_start_time.as_deref() else {
        return false;
    };
    process_start_time(st.pid).as_deref() == Some(expected)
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

pub fn load_state(project_dir: &Path) -> Result<(PathBuf, Option<ManagedSessionState>), String> {
    let (_, hash) = project_hash(project_dir)?;
    let rdir = runtime_dir()?;
    let state_path = rdir.join(format!("{hash}.json"));
    let Ok(text) = read_to_string_nofollow(&state_path) else {
        return Ok((state_path, None));
    };
    let mut parsed = serde_json::from_str::<ManagedSessionState>(&text).ok();
    if let Some(st) = parsed.as_mut() {
        st.log_path = rdir
            .join(format!("{hash}.log"))
            .to_string_lossy()
            .into_owned();
        st.touch_path = rdir
            .join(format!("{hash}.touch"))
            .to_string_lossy()
            .into_owned();
    }
    Ok((state_path, parsed))
}

pub fn save_state(state_path: &Path, state: &ManagedSessionState) -> Result<(), String> {
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| format!("failed to serialize session state: {e}"))?;
    write_private_nofollow(state_path, json.as_bytes())
        .map_err(|e| format!("failed to write {}: {e}", state_path.display()))
}

pub fn touch_activity(touch_path: &str) {
    let _ = write_private_nofollow(Path::new(touch_path), now_ms().to_string().as_bytes());
}

/// Exclusive per-project advisory lock (`flock`) serializing the check-and-spawn critical
/// section so concurrent `warm-up` / `run-changed` invocations never boot duplicate JVMs.
/// The lock is released when the guard (file descriptor) is dropped.
struct ProjectLock {
    _file: File,
}

fn lock_project(rdir: &Path, hash: &str) -> Result<ProjectLock, String> {
    let lock_path = rdir.join(format!("{hash}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|e| format!("failed to open lock {}: {e}", lock_path.display()))?;
    use std::os::fd::AsRawFd;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(format!(
            "failed to lock {}: {}",
            lock_path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(ProjectLock { _file: file })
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

/// Poll a booting daemon's log until it announces a reachable nREPL port.
fn wait_for_daemon_port(
    pid: u32,
    log_path: &Path,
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
        if let Ok(content) = fs::read_to_string(log_path)
            && let Some(p) = parse_port_from_log(&content)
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

fn discover_dot_nrepl_port(canon: &Path) -> Option<u16> {
    let dot_port = canon.join(".nrepl-port");
    if !dot_port.is_file() {
        return None;
    }
    let txt = fs::read_to_string(&dot_port).ok()?;
    let port = txt.trim().parse::<u16>().ok()?;
    probe_nrepl(port, Duration::from_secs(2)).then_some(port)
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
    let ttl_ms = idle_ttl_sec.saturating_mul(1000);
    let preload = preload_expr(&crate::code_intel::hub_namespaces(canon, config, 2));
    let boot_expr = format!(
        "(require (quote nrepl.server)) \
         (let [s (nrepl.server/start-server :bind \"127.0.0.1\" :port 0) \
               tf (java.io.File. \"{touch_escaped}\") \
               sf (java.io.File. \"{state_escaped}\") \
               ttl {ttl_ms}] \
           (println (str \"nREPL server started on port \" (:port s))) \
           (flush) \
           {preload} \
           (loop [] \
             (Thread/sleep 15000) \
             (when (and (pos? ttl) (.exists tf) (> (- (System/currentTimeMillis) (.lastModified tf)) ttl)) \
               (nrepl.server/stop-server s) \
               (.delete sf) \
               (.delete tf) \
               (System/exit 0)) \
             (recur)))"
    );

    let sdeps = format!(
        "{{:aliases {{:__cljember_nrepl {{:extra-deps {{nrepl/nrepl {{:mvn/version \"1.3.1\"}}}} :main-opts [\"-e\" {}]}}}}}}",
        serde_json::to_string(&boot_expr).map_err(|e| format!("boot expr encode error: {e}"))?
    );
    let mut alias_flag = String::from("-M");
    for a in &config.aliases {
        alias_flag.push(':');
        alias_flag.push_str(a.trim_start_matches(':'));
    }
    alias_flag.push_str(":__cljember_nrepl");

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
        .args(jvm_boot_flags())
        .arg("-Sdeps")
        .arg(&sdeps)
        .arg(&alias_flag)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));
    for (k, v) in &config.extra_env {
        cmd.env(k, v);
    }
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn clojure nREPL daemon: {e}"))?;
    let pid = child.id();
    let pid_start_time = process_start_time(pid);

    let state = ManagedSessionState {
        project_dir: canon.to_string_lossy().into_owned(),
        pid,
        pid_start_time,
        port: 0,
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
    /// Alive, matching manifest, and reachable on `state.port`.
    Ready(ManagedSessionState),
    /// Alive, matching manifest, still booting (`port == 0`).
    Booting(ManagedSessionState),
    /// No usable daemon (none recorded, stale, or mismatched; stale ones are killed).
    Absent,
}

fn classify_managed(
    canon: &Path,
    state_path: &Path,
    config: &ProjectConfig,
    manifest_hash: &str,
    fresh_session: bool,
) -> Result<ManagedStatus, String> {
    let Some(st) = load_state(canon)?.1 else {
        return Ok(ManagedStatus::Absent);
    };
    let alive = is_managed_daemon_alive(&st);
    let matching = st.manifest_hash == manifest_hash && st.aliases == config.aliases;
    if !fresh_session && alive && matching {
        if st.port == 0 {
            return Ok(ManagedStatus::Booting(st));
        }
        if probe_nrepl(st.port, Duration::from_secs(2)) {
            return Ok(ManagedStatus::Ready(st));
        }
    }
    if alive {
        kill_pid(st.pid);
    }
    let _ = fs::remove_file(state_path);
    Ok(ManagedStatus::Absent)
}

pub fn ensure_session(
    project_dir: &Path,
    config: &ProjectConfig,
    port_override: Option<u16>,
    fresh_session: bool,
    idle_ttl_sec: u64,
    startup_timeout: Duration,
) -> Result<(SessionSummary, Option<ManagedSessionState>, PathBuf), String> {
    let (canon, hash) = project_hash(project_dir)?;
    let rdir = runtime_dir()?;
    let state_path = rdir.join(format!("{hash}.json"));
    let project_dir_str = canon.to_string_lossy().into_owned();

    // 1. Explicit --port
    if let Some(port) = port_override {
        if !probe_nrepl(port, Duration::from_secs(2)) {
            return Err(format!("nREPL on explicit port {port} is not reachable"));
        }
        return Ok((
            SessionSummary {
                kind: "external".to_string(),
                port,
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
    if !fresh_session && let Some(port) = discover_dot_nrepl_port(&canon) {
        let existing_state = load_state(&canon)?.1;
        return Ok((
            SessionSummary {
                kind: "discovered".to_string(),
                port,
                pid: None,
                aliases: config.aliases.clone(),
                cold_started: false,
                startup_ms: 0,
                project_dir: project_dir_str,
            },
            existing_state,
            state_path,
        ));
    }

    let manifest_hash = compute_manifest_hash(&canon, config);
    let t0 = Instant::now();

    // 3. Under the project lock: reuse a ready daemon, attach to a booting one, or spawn.
    let lock = lock_project(&rdir, &hash)?;
    let (mut child, mut st, cold_started) =
        match classify_managed(&canon, &state_path, config, &manifest_hash, fresh_session)? {
            ManagedStatus::Ready(mut st) => {
                drop(lock);
                st.last_used_ms = now_ms();
                touch_activity(&st.touch_path);
                let _ = save_state(&state_path, &st);
                return Ok((
                    SessionSummary {
                        kind: "managed".to_string(),
                        port: st.port,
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
            ManagedStatus::Absent => {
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
    let port = match wait_for_daemon_port(st.pid, &log_path, child.as_mut(), startup_timeout) {
        Ok(p) => p,
        Err(e) => {
            if is_managed_daemon_alive(&st) {
                kill_pid(st.pid);
            }
            let _ = fs::remove_file(&state_path);
            return Err(e);
        }
    };

    let _lock = lock_project(&rdir, &hash)?;
    // Another attaching process may already have recorded the port (and AST snapshots).
    if let Some(latest) = load_state(&canon)?.1
        && latest.pid == st.pid
    {
        st = latest;
    }
    st.port = port;
    st.last_used_ms = now_ms();
    touch_activity(&st.touch_path);
    save_state(&state_path, &st)?;

    Ok((
        SessionSummary {
            kind: "managed".to_string(),
            port,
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
    pub log_path: Option<String>,
    pub project_dir: String,
    pub elapsed_ms: u64,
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
    if wait {
        let (session, state, _) = ensure_session(
            project_dir,
            config,
            None,
            false,
            idle_ttl_sec,
            startup_timeout,
        )?;
        return Ok(WarmUpReport {
            status: "OK".to_string(),
            action: "ready".to_string(),
            pid: session.pid,
            port: session.port,
            log_path: state.map(|s| s.log_path),
            project_dir: session.project_dir,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        });
    }

    let (canon, hash) = project_hash(project_dir)?;
    let rdir = runtime_dir()?;
    let state_path = rdir.join(format!("{hash}.json"));
    let project_dir_str = canon.to_string_lossy().into_owned();

    if let Some(port) = discover_dot_nrepl_port(&canon) {
        return Ok(WarmUpReport {
            status: "OK".to_string(),
            action: "discovered".to_string(),
            pid: None,
            port,
            log_path: None,
            project_dir: project_dir_str,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        });
    }

    let manifest_hash = compute_manifest_hash(&canon, config);
    let _lock = lock_project(&rdir, &hash)?;
    let (action, st) = match classify_managed(&canon, &state_path, config, &manifest_hash, false)? {
        ManagedStatus::Ready(st) => {
            touch_activity(&st.touch_path);
            ("reused", st)
        }
        ManagedStatus::Booting(st) => ("booting", st),
        ManagedStatus::Absent => {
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
        log_path: Some(st.log_path),
        project_dir: project_dir_str,
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
}

fn read_log_tail(path: &Path, max_chars: usize) -> String {
    let Ok(s) = fs::read_to_string(path) else {
        return String::new();
    };
    if s.len() <= max_chars {
        s
    } else {
        let mut start = s.len() - max_chars;
        while start < s.len() && !s.is_char_boundary(start) {
            start += 1;
        }
        s[start..].to_string()
    }
}

pub fn list_sessions() -> Result<Vec<SessionSummary>, String> {
    let rdir = runtime_dir()?;
    let mut out = Vec::new();
    let entries =
        fs::read_dir(&rdir).map_err(|e| format!("failed to read {}: {e}", rdir.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(txt) = read_to_string_nofollow(&p)
            && let Ok(st) = serde_json::from_str::<ManagedSessionState>(&txt)
        {
            let alive = is_managed_daemon_alive(&st);
            if alive && (st.port == 0 || probe_nrepl(st.port, Duration::from_millis(500))) {
                out.push(SessionSummary {
                    kind: "managed".to_string(),
                    port: st.port,
                    pid: Some(st.pid),
                    aliases: st.aliases,
                    cold_started: false,
                    startup_ms: 0,
                    project_dir: st.project_dir,
                });
            } else {
                let _ = fs::remove_file(&p);
            }
        }
    }
    out.sort_by(|a, b| a.project_dir.cmp(&b.project_dir));
    Ok(out)
}

pub fn stop_session(project_dir: &Path) -> Result<bool, String> {
    let (state_path, state_opt) = load_state(project_dir)?;
    let Some(st) = state_opt else {
        return Ok(false);
    };
    let was_alive = is_managed_daemon_alive(&st);
    if was_alive {
        kill_pid(st.pid);
    }
    let _ = fs::remove_file(&state_path);
    let _ = fs::remove_file(&st.touch_path);
    Ok(was_alive)
}
