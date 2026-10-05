//! devforge GPUI front-end (M4): a pure IPC client of `devforge_core::ipc`,
//! same contract as the TUI — engine owns all state (plan/spec.md "IPC").

fn main() -> anyhow::Result<()> {
    devforge_gpui::run()?;
    Ok(())
}
