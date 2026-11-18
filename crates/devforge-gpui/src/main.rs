//! devforge GPUI front-end (M4): a pure IPC client of `devforge_core::ipc`,
//! same contract as the TUI — engine owns all state (plan/spec.md "IPC").

use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    // Socket resolution matches the TUI/CLI: env override, else the
    // well-known per-repo path (the daemon boots from the repo root).
    let socket = std::env::var("DEVFORGE_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(devforge_core::ipc::DEFAULT_SOCKET_PATH));
    devforge_gpui::run(&socket)
}
