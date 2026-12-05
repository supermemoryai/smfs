//! Daemon lifecycle + IPC.
//!
//! The `smfs` binary can run as either a short-lived CLI invocation (e.g.
//! `smfs list`) or as a long-lived background daemon that owns an active
//! mount. This module is what the daemon side uses internally — the
//! `smfs` crate wires subcommands to [`client::send_request`] for the CLI
//! side and spawns [`ipc::serve`] inside the daemon body.
//!
//! ## Directory layout
//!
//! ```text
//! <cache_dir>/
//! ├── <namespace>.db                  # SQLite cache (already existed pre-M9)
//! ├── sockets/<namespace>.sock        # Unix IPC socket
//! ├── pids/<namespace>.pid            # daemon pid
//! └── logs/<namespace>.log            # per-namespace rolling log
//! ```

pub mod client;
pub mod ipc;
pub mod protocol;

use std::path::PathBuf;

use crate::config::cache_dir;

pub fn sockets_dir() -> PathBuf {
    cache_dir().join("sockets")
}
pub fn pids_dir() -> PathBuf {
    cache_dir().join("pids")
}
pub fn logs_dir() -> PathBuf {
    cache_dir().join("logs")
}
pub fn startup_dir() -> PathBuf {
    cache_dir().join("startup")
}

pub fn socket_path(namespace: &str) -> PathBuf {
    sockets_dir().join(format!("{namespace}.sock"))
}
pub fn pid_path(namespace: &str) -> PathBuf {
    pids_dir().join(format!("{namespace}.pid"))
}
pub fn log_path(namespace: &str) -> PathBuf {
    logs_dir().join(format!("{namespace}.log"))
}
pub fn startup_path(namespace: &str) -> PathBuf {
    startup_dir().join(format!("{namespace}.json"))
}

/// Create `sockets/`, `pids/`, `logs/` subdirectories if missing.
pub fn ensure_dirs() -> std::io::Result<()> {
    std::fs::create_dir_all(sockets_dir())?;
    std::fs::create_dir_all(pids_dir())?;
    std::fs::create_dir_all(logs_dir())?;
    std::fs::create_dir_all(startup_dir())?;
    Ok(())
}

/// Is the given pid alive? POSIX: shells out to `kill -0 <pid>`, which
/// does not actually send a signal — it's just a liveness probe that
/// succeeds iff the process exists and we're permitted to signal it.
/// Using a subprocess avoids needing `unsafe` (the crate is
/// `#![forbid(unsafe_code)]`). Linux reads `/proc` instead: minimal
/// container images have no `kill` program.
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    if let Some(alive) = alive_per_proc(std::path::Path::new("/proc"), pid) {
        return alive;
    }
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// `None` when there is no process table under `proc`. Zombies count as gone.
#[cfg(target_os = "linux")]
fn alive_per_proc(proc: &std::path::Path, pid: u32) -> Option<bool> {
    if !proc.join("self").exists() {
        return None;
    }
    let entry = proc.join(pid.to_string());
    match std::fs::read_to_string(entry.join("stat")) {
        // "<pid> (<name>) <state> ..."; the name may itself contain ')'.
        Ok(stat) => {
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.trim_start().chars().next());
            Some(!matches!(state, Some('Z' | 'X' | 'x')))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => Some(entry.exists()),
    }
}

/// Read the pid from a per-namespace pid file, or return None.
pub fn read_pid(namespace: &str) -> Option<u32> {
    std::fs::read_to_string(pid_path(namespace))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Remove leftover socket/pid files from a previous run whose daemon
/// isn't alive anymore. Returns true if anything was cleaned.
pub fn cleanup_stale(namespace: &str) -> bool {
    let mut cleaned = false;
    match read_pid(namespace) {
        Some(pid) if !pid_alive(pid) => {
            let _ = std::fs::remove_file(pid_path(namespace));
            let _ = std::fs::remove_file(socket_path(namespace));
            let _ = std::fs::remove_file(startup_path(namespace));
            cleaned = true;
        }
        None if socket_path(namespace).exists() => {
            let _ = std::fs::remove_file(socket_path(namespace));
            let _ = std::fs::remove_file(startup_path(namespace));
            cleaned = true;
        }
        _ => {}
    }
    cleaned
}
