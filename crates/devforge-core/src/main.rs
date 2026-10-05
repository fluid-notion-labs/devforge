//! `devforge` daemon: engine + IPC socket. Prints the socket path on boot.

use std::process::{Command, Stdio};
use std::sync::Arc;

use devforge_core::server::Engine;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("serve") => serve().await,
        Some(other) => {
            anyhow::bail!("unknown command `{other}` (usage: devforge [serve])");
        }
        None => run().await,
    }
}

/// `devforge serve`: detach — re-exec self in a new session (setsid via
/// pre_exec), stdio redirected to `.devforge/daemon.log`; parent returns.
async fn serve() -> anyhow::Result<()> {
    if std::env::var_os("DEVFORGE_FOREGROUND").is_some() {
        return run().await;
    }
    let root = std::env::current_dir()?;
    let log = root.join(".devforge/daemon.log");
    std::fs::create_dir_all(log.parent().unwrap())?;
    let logf = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)?;
    let errf = logf.try_clone()?;
    let exe = std::env::current_exe()?;
    use std::os::unix::process::CommandExt;
    // `pre_exec` is unsafe because it runs between fork and exec: nothing here
    // may allocate; libc::setsid just makes a syscall and returns its result.
    let child = unsafe {
        Command::new(&exe)
            .arg("serve")
            .env("DEVFORGE_FOREGROUND", "1")
            .stdout(Stdio::from(logf))
            .stderr(Stdio::from(errf))
            .stdin(Stdio::null())
            .pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
            .spawn()?
    };
    println!(
        "devforge: detached (pid {}), logs at {}",
        child.id(),
        log.display()
    );
    Ok(())
}

async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "devforge_core=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let root = std::env::current_dir()?;
    let engine = Arc::new(Engine::open(root).await?);

    let socket = engine.socket_path().await;
    println!("devforge: IPC socket at {}", socket.display());

    engine.serve().await?;
    Ok(())
}
