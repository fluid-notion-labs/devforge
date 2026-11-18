//! IPC contract: control verbs + state stream over the local socket.
//! Seat of truth is the daemon; TUI, GPUI, and MCP are all clients of these types.

use serde::{Deserialize, Serialize};

use crate::state::Transition;

/// Request/response control verbs (JSON over the socket).
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "verb")]
pub enum Verb {
    ScenarioStart {
        profile: Option<String>,
    },
    ScenarioStop,
    ServiceStart {
        name: String,
        wait_for_ready: Option<bool>,
    },
    ServiceRestart {
        name: String,
    },
    ServiceStop {
        name: String,
    },
    JobRun {
        name: String,
    },
    ScenarioStatus,
    ServiceLogs {
        name: String,
        tail: Option<usize>,
        /// Backwards pagination: rows strictly older than this ms epoch.
        /// (Details in spec: default medium tail; scroll-up lazy-load.)
        before: Option<u64>,
    },
    EventQuery {
        filter: Option<String>,
    },
    ScenarioReload,
    /// Enumerate `package.json` scripts under the service cwd (npm/wrangler
    /// reveal their bindable argv; see spec: Providers).
    NpmScripts {
        name: String,
    },
    /// Subscribe to the push channel. Does not get a per-verb reply: the
    /// connection switches to a one-way stream of `StreamEvent` lines
    /// (`Reply::Ok {"subscribed": true}` is sent once, first, for framing).
    Subscribe {},
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "reply", content = "data")]
pub enum Reply {
    Ok(serde_json::Value),
    Err { message: String },
}

/// Push channel: every transition / build signal, fanned to all subscribers.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "data")]
#[derive(Clone)]
pub enum StreamEvent {
    Transition(Transition),
    BuildSignal {
        service: String,
        signal: String,
    },
    /// Live log line (following panes); `at` matches the sqlite row.
    LogLine {
        service: String,
        at: u64,
        line: String,
    },
}

pub const DEFAULT_SOCKET_PATH: &str = ".devforge/socket";

/// Row of a `service_logs` reply payload and of `log_line` store rows.
/// Lives here (the wire module) so contract-only front-ends need no engine.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LogRow {
    pub at: u64,
    pub line: String,
}

/// Spawn the engine sibling binary detached (`devforge serve`):
/// re-exec under setsid, stdio → `<root>/.devforge/daemon.log`, parent
/// returns with the child handle. Shared by the TUI and CLI on-demand boot.
pub fn spawn_detached_daemon(root: &std::path::Path) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    // Engine binary lives next to us (same target dir / install prefix).
    let engine = std::env::current_exe()?
        .parent()
        .ok_or_else(|| std::io::Error::other("no parent dir"))?
        .join("devforge-core");
    if !engine.is_file() {
        return Err(std::io::Error::other(format!(
            "{} not found — install the daemon or run `devforge serve` by hand",
            engine.display()
        )));
    }
    let log = root.join(".devforge/daemon.log");
    std::fs::create_dir_all(log.parent().expect("root has a parent"))?;
    let logf = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)?;
    let errf = logf.try_clone()?;
    // `pre_exec` is unsafe because it runs between fork and exec: nothing here
    // may allocate; libc::setsid just makes a syscall and returns its result.
    unsafe {
        Command::new(&engine)
            .arg("serve")
            .env("DEVFORGE_FOREGROUND", "1")
            // The daemon takes its repo root from its cwd; anchor it to
            // `root` so GUI clients can spawn it from any working dir.
            .current_dir(root)
            .stdout(Stdio::from(logf))
            .stderr(Stdio::from(errf))
            .stdin(Stdio::null())
            .pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
            .spawn()
    }
}
