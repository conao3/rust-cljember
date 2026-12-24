//! `clj-kondo` invocation and findings.

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct LintFinding {
    pub file: String,
    pub row: u64,
    pub col: u64,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct LintResult {
    pub status: String,
    pub duration_ms: u64,
    pub errors: u64,
    pub warnings: u64,
    pub findings: Vec<LintFinding>,
}

#[derive(Debug, Deserialize)]
struct KondoJson {
    findings: Vec<KondoFinding>,
}

#[derive(Debug, Deserialize)]
struct KondoFinding {
    filename: String,
    row: u64,
    col: u64,
    level: String,
    message: String,
}

pub fn run_clj_kondo(project_dir: &Path, files: &[String]) -> Option<LintResult> {
    run_clj_kondo_with_timeout(project_dir, files, Duration::from_secs(30))
}

pub fn run_clj_kondo_with_timeout(
    project_dir: &Path,
    files: &[String],
    timeout: Duration,
) -> Option<LintResult> {
    if files.is_empty() {
        return Some(LintResult {
            status: "ok".to_string(),
            duration_ms: 0,
            errors: 0,
            warnings: 0,
            findings: Vec::new(),
        });
    }
    let t0 = Instant::now();
    let mut cmd = Command::new("clj-kondo");
    cmd.current_dir(project_dir)
        .arg("--config")
        .arg("{:output {:format :json}}")
        .arg("--lint")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for f in files {
        if f.starts_with('-') {
            cmd.arg(format!("./{f}"));
        } else {
            cmd.arg(f);
        }
    }
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let Ok(mut child) = cmd.spawn() else {
        return Some(LintResult {
            status: "skip".to_string(),
            duration_ms: t0.elapsed().as_millis() as u64,
            errors: 0,
            warnings: 0,
            findings: Vec::new(),
        });
    };
    let pid = child.id();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe.take() {
            let _ = std::io::Read::read_to_end(&mut r, &mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe.take() {
            let _ = std::io::Read::read_to_end(&mut r, &mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let timed_out = loop {
        match child.try_wait() {
            Ok(Some(_)) => break false,
            Ok(None) => {
                if Instant::now() >= deadline {
                    unsafe {
                        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break true;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                unsafe {
                    libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                break true;
            }
        }
    };
    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    let duration_ms = t0.elapsed().as_millis() as u64;
    if timed_out {
        return Some(LintResult {
            status: "failed".to_string(),
            duration_ms,
            errors: 1,
            warnings: 0,
            findings: vec![LintFinding {
                file: String::new(),
                row: 0,
                col: 0,
                level: "error".to_string(),
                message: format!("clj-kondo timed out after {} ms", timeout.as_millis()),
            }],
        });
    }
    let parsed: KondoJson = match serde_json::from_slice(&stdout_bytes) {
        Ok(p) => p,
        Err(_) => {
            return Some(LintResult {
                status: "error".to_string(),
                duration_ms,
                errors: 1,
                warnings: 0,
                findings: vec![LintFinding {
                    file: String::new(),
                    row: 0,
                    col: 0,
                    level: "error".to_string(),
                    message: String::from_utf8_lossy(&stderr_bytes).trim().to_string(),
                }],
            });
        }
    };
    let mut errors = 0u64;
    let mut warnings = 0u64;
    let mut findings = Vec::new();
    for f in parsed.findings {
        if f.level == "error" {
            errors += 1;
        } else if f.level == "warning" {
            warnings += 1;
        }
        if findings.len() < 40 {
            findings.push(LintFinding {
                file: f.filename,
                row: f.row,
                col: f.col,
                level: f.level,
                message: f.message,
            });
        }
    }
    let status = if errors > 0 {
        "failed"
    } else if warnings > 0 {
        "warn"
    } else {
        "ok"
    };
    Some(LintResult {
        status: status.to_string(),
        duration_ms,
        errors,
        warnings,
        findings,
    })
}
