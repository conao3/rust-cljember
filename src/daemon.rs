use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::bencode::NreplClient;
use crate::deps_edn::ProjectConfig;
use crate::ns_graph::DefInfo;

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

pub fn runtime_dir() -> Result<PathBuf, String> {
    let base = if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        PathBuf::from(xdg)
    } else {
        let uid = unsafe { libc::getuid() };
        PathBuf::from(format!("/tmp/cljember-runtime-{uid}"))
    };
    let dir = base.join("cljember");
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create runtime dir {}: {e}", dir.display()))?;
    Ok(dir)
}

fn hex_digest(bytes: &[u8]) -> String {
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
    for lr in &config.local_roots {
        let p = project_dir.join(lr).join("deps.edn");
        hasher.update(lr.as_bytes());
        if let Ok(bytes) = fs::read(&p) {
            hasher.update(&bytes);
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
    let state_path = runtime_dir()?.join(format!("{hash}.json"));
    if !state_path.is_file() {
        return Ok((state_path, None));
    }
    let text = fs::read_to_string(&state_path).unwrap_or_default();
    let parsed = serde_json::from_str::<ManagedSessionState>(&text).ok();
    Ok((state_path, parsed))
}

pub fn save_state(state_path: &Path, state: &ManagedSessionState) -> Result<(), String> {
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| format!("failed to serialize session state: {e}"))?;
    fs::write(state_path, json)
        .map_err(|e| format!("failed to write {}: {e}", state_path.display()))
}

pub fn touch_activity(touch_path: &str) {
    let _ = fs::write(touch_path, now_ms().to_string());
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
                project_dir: canon.to_string_lossy().into_owned(),
            },
            None,
            state_path,
        ));
    }

    // 2. Existing .nrepl-port in project directory (unless --fresh-session)
    let dot_port = canon.join(".nrepl-port");
    if !fresh_session
        && dot_port.is_file()
        && let Ok(txt) = fs::read_to_string(&dot_port)
        && let Ok(port) = txt.trim().parse::<u16>()
        && probe_nrepl(port, Duration::from_secs(2))
    {
        let existing_state = load_state(&canon)?.1;
        return Ok((
            SessionSummary {
                kind: "discovered".to_string(),
                port,
                pid: None,
                aliases: config.aliases.clone(),
                cold_started: false,
                startup_ms: 0,
                project_dir: canon.to_string_lossy().into_owned(),
            },
            existing_state,
            state_path,
        ));
    }

    let manifest_hash = compute_manifest_hash(&canon, config);

    // 3. Reuse existing managed daemon if alive & manifest matches
    if let Some(mut st) = load_state(&canon)?.1 {
        let alive = is_pid_alive(st.pid);
        if !fresh_session
            && alive
            && st.manifest_hash == manifest_hash
            && st.aliases == config.aliases
            && probe_nrepl(st.port, Duration::from_secs(2))
        {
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
                    project_dir: canon.to_string_lossy().into_owned(),
                },
                Some(st),
                state_path,
            ));
        }
        if alive {
            kill_pid(st.pid);
        }
        let _ = fs::remove_file(&state_path);
    }

    // 4. Spawn new managed background nREPL without touching project's .nrepl-port
    let t0 = Instant::now();
    let log_path = rdir.join(format!("{hash}.log"));
    let touch_path = rdir.join(format!("{hash}.touch"));
    touch_activity(&touch_path.to_string_lossy());

    let touch_escaped = touch_path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let ttl_ms = idle_ttl_sec.saturating_mul(1000);
    let boot_expr = format!(
        "(require (quote nrepl.server)) \
         (let [s (nrepl.server/start-server :bind \"127.0.0.1\" :port 0) \
               tf (java.io.File. \"{touch_escaped}\") \
               ttl {ttl_ms}] \
           (println (str \"CLJEMBER_NREPL_PORT=\" (:port s))) \
           (flush) \
           (loop [] \
             (Thread/sleep 15000) \
             (when (and (pos? ttl) (.exists tf) (> (- (System/currentTimeMillis) (.lastModified tf)) ttl)) \
               (nrepl.server/stop-server s) \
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

    let log_file = File::create(&log_path)
        .map_err(|e| format!("failed to create daemon log {}: {e}", log_path.display()))?;
    let log_err = OpenOptions::new()
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("failed to open daemon log {}: {e}", log_path.display()))?;

    let mut cmd = Command::new("clojure");
    cmd.current_dir(&canon)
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

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn clojure nREPL daemon: {e}"))?;
    let pid = child.id();

    let deadline = Instant::now() + startup_timeout;
    let mut discovered_port: Option<u16> = None;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            let log_tail = read_log_tail(&log_path, 2000);
            return Err(format!(
                "managed nREPL daemon exited early ({status}). Log:\n{log_tail}"
            ));
        }
        if let Ok(content) = fs::read_to_string(&log_path) {
            for line in content.lines() {
                if let Some(rest) = line.strip_prefix("CLJEMBER_NREPL_PORT=")
                    && let Ok(p) = rest.trim().parse::<u16>()
                {
                    discovered_port = Some(p);
                    break;
                }
            }
        }
        if let Some(p) = discovered_port
            && probe_nrepl(p, Duration::from_secs(2))
        {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    let Some(port) = discovered_port else {
        kill_pid(pid);
        let log_tail = read_log_tail(&log_path, 2000);
        return Err(format!(
            "timed out waiting for managed nREPL daemon to start after {}s. Log:\n{log_tail}",
            startup_timeout.as_secs()
        ));
    };

    let startup_ms = t0.elapsed().as_millis() as u64;
    let state = ManagedSessionState {
        project_dir: canon.to_string_lossy().into_owned(),
        pid,
        port,
        aliases: config.aliases.clone(),
        manifest_hash,
        started_at_ms: now_ms(),
        last_used_ms: now_ms(),
        idle_ttl_sec,
        log_path: log_path.to_string_lossy().into_owned(),
        touch_path: touch_path.to_string_lossy().into_owned(),
        ast_snapshots: BTreeMap::new(),
    };
    save_state(&state_path, &state)?;

    Ok((
        SessionSummary {
            kind: "managed".to_string(),
            port,
            pid: Some(pid),
            aliases: config.aliases.clone(),
            cold_started: true,
            startup_ms,
            project_dir: canon.to_string_lossy().into_owned(),
        },
        Some(state),
        state_path,
    ))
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
        if let Ok(txt) = fs::read_to_string(&p)
            && let Ok(st) = serde_json::from_str::<ManagedSessionState>(&txt)
        {
            if is_pid_alive(st.pid) && probe_nrepl(st.port, Duration::from_millis(500)) {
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
    let was_alive = is_pid_alive(st.pid);
    if was_alive {
        kill_pid(st.pid);
    }
    let _ = fs::remove_file(&state_path);
    let _ = fs::remove_file(&st.touch_path);
    Ok(was_alive)
}
