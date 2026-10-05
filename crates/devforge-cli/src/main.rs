//! `devforge-cli`: one-shot IPC client for the engine socket. Same contract
//! as the TUI/GPUI — verbs in, replies out; the daemon owns all state.
//! Arg style matches the daemon (`serve` subcommand); no clap.

use anyhow::Context as _;
use std::path::{Path, PathBuf};

use devforge_core::client::Client;
use devforge_core::ipc::Verb;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let socket = std::env::var("DEVFORGE_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(devforge_core::ipc::DEFAULT_SOCKET_PATH));

    let mut client = connect(socket).await?;
    run(&mut client, &args).await
}

/// Connect or spawn a detached daemon and retry (same handshake as the TUI):
/// poll by connecting — a stale socket file from a killed daemon refuses
/// connections, existence alone says nothing.
async fn connect(socket: PathBuf) -> anyhow::Result<Client> {
    if let Ok(c) = Client::connect(&socket).await {
        return Ok(c);
    }
    devforge_core::ipc::spawn_detached_daemon(Path::new(".")).map_err(|why| {
        anyhow::anyhow!("no daemon on {} and spawn failed: {why}", socket.display())
    })?;
    for _ in 0..50 {
        if let Ok(c) = Client::connect(&socket).await {
            return Ok(c);
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    anyhow::bail!(
        "spawned the daemon, but {} is still not answering after ~10s (see .devforge/daemon.log)",
        socket.display()
    );
}

async fn run(client: &mut Client, args: &[String]) -> anyhow::Result<()> {
    match args.first().map(String::as_str) {
        Some("status") | None => status(client).await,
        Some("start") => start(client, args).await,
        Some("stop") => {
            named(client, args, "stop", |name| Verb::ServiceStop {
                name: name.to_string(),
            })
            .await
        }
        Some("restart") => {
            named(client, args, "restart", |name| Verb::ServiceRestart {
                name: name.to_string(),
            })
            .await
        }
        Some("logs") => logs(client, args).await,
        Some("jobs") => jobs(client).await,
        Some("run") => run_job(client, args).await,
        Some("reload") => {
            ok(client, Verb::ScenarioReload).await?;
            println!("scenario reloaded");
            status(client).await
        }
        Some("scripts") => scripts(client, args).await,
        Some(other) => anyhow::bail!(
            "unknown command `{other}`\n\nusage: devforge-cli [status|start|stop|restart|logs|jobs|run|scripts]"
        ),
    }
}

async fn status(client: &mut Client) -> anyhow::Result<()> {
    let status = client.status().await?;
    println!(
        "scenario {} — profile: {}",
        status.name,
        status.profile.as_deref().unwrap_or("none")
    );
    for s in &status.services {
        let port = s.port.map(|p| format!(":{p}")).unwrap_or_default();
        let lazy = if s.lazy { " (lazy)" } else { "" };
        println!("  {:<16} {:?}{}{}", s.name, s.state, port, lazy);
    }
    Ok(())
}

async fn start(client: &mut Client, args: &[String]) -> anyhow::Result<()> {
    // devforge-cli start [SERVICE] [-w] / start profile:NAME; bare = default profile
    let mut wait_for_ready = None;
    let mut name: Option<String> = None;
    for a in &args[1..] {
        match a.as_str() {
            "-w" | "--wait" => wait_for_ready = Some(true),
            _ => name = Some(a.clone()),
        }
    }
    match name {
        None => {
            let reply = client.start_profile(None).await?;
            println!("started [{}]", reply.started.join(", "));
            show_warnings(&reply.warnings);
            show_errors(&reply.errors);
        }
        Some(n) => match n.strip_prefix("profile:") {
            Some(p) => {
                let reply = client.start_profile(Some(p.to_string())).await?;
                println!("started profile {p} [{}]", reply.started.join(", "));
                show_warnings(&reply.warnings);
                show_errors(&reply.errors);
            }
            None => {
                let v = client
                    .start(&n, wait_for_ready)
                    .await?
                    .get("state")
                    .cloned()
                    .unwrap_or_default();
                println!("{n}: {v}");
            }
        },
    }
    Ok(())
}

fn show_warnings(warnings: &[String]) {
    if warnings.is_empty() {
        return;
    }
    println!("warnings:");
    for w in warnings {
        println!("  - {w}");
    }
}

fn show_errors(errors: &[String]) {
    if errors.is_empty() {
        return;
    }
    println!("errors:");
    for e in errors {
        println!("  - {e}");
    }
}

async fn named(
    client: &mut Client,
    args: &[String],
    cmd: &str,
    make: impl Fn(&str) -> Verb,
) -> anyhow::Result<()> {
    let name = args
        .get(1)
        .ok_or_else(|| anyhow::anyhow!("usage: devforge-cli {cmd} SERVICE"))?;
    let v = ok(client, make(name)).await?;
    if v.get("stopped").is_some() {
        println!("{name}: stopped");
    } else {
        println!("{name}: {v}");
    }
    Ok(())
}

async fn logs(client: &mut Client, args: &[String]) -> anyhow::Result<()> {
    let mut name: Option<String> = None;
    let mut tail = 50usize;
    let mut argv = args.iter().skip(1);
    while let Some(a) = argv.next() {
        match a.as_str() {
            "--tail" | "-n" => {
                tail = argv.next().and_then(|v| v.parse().ok()).unwrap_or(tail);
            }
            _ => name = Some(a.to_string()),
        }
    }
    let name =
        name.ok_or_else(|| anyhow::anyhow!("usage: devforge-cli logs SERVICE [--tail N]"))?;
    let logs = client.logs(&name, tail).await?;
    for line in logs.lines {
        println!("{}", line.line);
    }
    Ok(())
}

async fn jobs(client: &mut Client) -> anyhow::Result<()> {
    let status = client.status().await?;
    if status.jobs.is_empty() {
        println!("no jobs in the scenario");
    }
    for job in &status.jobs {
        let stale = if job.stale { "  STALE" } else { "" };
        println!(
            "  {:<16} run with devforge-cli run {}{}",
            job.name, job.name, stale
        );
    }
    Ok(())
}

async fn ok(client: &mut Client, verb: Verb) -> anyhow::Result<serde_json::Value> {
    match client.call(&verb).await {
        devforge_core::ipc::Reply::Ok(v) => Ok(v),
        devforge_core::ipc::Reply::Err { message } => anyhow::bail!("{message}"),
    }
}

async fn run_job(client: &mut Client, args: &[String]) -> anyhow::Result<()> {
    let name = args.get(1).context("usage: devforge-cli run JOB")?;
    let job = client.run_job(name).await?;
    let exit = job
        .exit_code
        .map(|c| c.to_string())
        .unwrap_or_else(|| "signal".into());
    println!(
        "{name}: exit {exit} ({})",
        if job.success { "ok" } else { "FAILED" }
    );
    for line in &job.tail {
        println!("  | {line}");
    }
    Ok(())
}

async fn scripts(client: &mut Client, args: &[String]) -> anyhow::Result<()> {
    let name = args.get(1).context("usage: devforge-cli scripts SERVICE")?;
    for script in client.npm_scripts(name).await? {
        println!("{script}");
    }
    Ok(())
}
