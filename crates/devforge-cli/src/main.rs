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

    // Offline commands (no daemon, no boot side effects).
    if args.first().map(String::as_str) == Some("discover") {
        return discover(&args);
    }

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
        Some("stop") => stop(client, args).await,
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
        Some("discover") => discover(args), // offline: no daemon needed
        Some(other) => anyhow::bail!(
            "unknown command `{other}`\n\nusage: devforge-cli [status|start|stop|restart|logs|jobs|run|scripts|discover]"
        ),
    }
}

/// `stop` (bare) or `stop all|profile:NAME` stops the whole scenario
/// (`ScenarioStop`); anything else names a single service.
async fn stop(client: &mut Client, args: &[String]) -> anyhow::Result<()> {
    let arg = args.get(1).map(String::as_str);
    if arg.is_none() || arg == Some("all") || arg.is_some_and(|n| n.starts_with("profile:")) {
        ok(client, Verb::ScenarioStop).await?;
        println!("stopped everything");
    } else {
        named(client, args, "stop", |name| Verb::ServiceStop {
            name: name.to_string(),
        })
        .await?;
    }
    Ok(())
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
        Some(n) => {
            // `all`/profile names win over service names (they usually aren't
            // services); explicit `profile:NAME` always forces a profile.
            let profiles = client.status().await?.profiles;
            if n == "all" || profiles.contains(&n) || n.starts_with("profile:") {
                let p = n.strip_prefix("profile:").unwrap_or(&n).to_string();
                let reply = client.start_profile(Some(p.clone())).await?;
                println!("started profile {p} [{}]", reply.started.join(", "));
                show_warnings(&reply.warnings);
                show_errors(&reply.errors);
            } else {
                let v = client
                    .start(&n, wait_for_ready)
                    .await?
                    .get("state")
                    .cloned()
                    .unwrap_or_default();
                println!("{n}: {v}");
            }
        }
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

// ---- discover ---------------------------------------------------------------

use std::collections::BTreeMap;

/// One discovery candidate: a directory that looks like a runnable unit.
struct Candidate {
    name: String,
    cwd: String,
    provider: &'static str, // npm | wrangler | cargo
    script: String,
    note: &'static str,
}

/// `devforge-cli discover [--write]`: scan the repo for runnable units and
/// print a draft scenario.toml (or write it to .devforge/scenario.toml with
/// --write, refusing to clobber). Polyglot heuristics, deliberately shallow:
/// package.json scripts (dev/start/serve first), wrangler.jsonc (wrangler
/// provider), Cargo.toml (needs a manual command; printed as a TODO).
/// The user checks and edits the draft — discover never guesses ports.
fn discover(args: &[String]) -> anyhow::Result<()> {
    let write = args.iter().any(|a| a == "--write" || a == "-w");
    let root = std::env::current_dir()?;
    let candidates = scan(&root);

    if candidates.is_empty() {
        anyhow::bail!(
            "nothing discovered under {} — package.json / wrangler.jsonc / Cargo.toml not found (depth 3)",
            root.display()
        );
    }

    let mut out = String::from(
        "# devforge scenario — drafted by `devforge-cli discover`, check before use\n# ports are NOT guessed: set them from the actual dev servers\n\n[scenario]\nname = \"",
    );
    out.push_str(
        &root
            .file_name()
            .map(|s| s.to_string_lossy().replace(['"', '\\'], ""))
            .unwrap_or_else(|| "scenario".into()),
    );
    out.push_str("\"\n\n");

    for c in &candidates {
        // cargo candidates need an explicit command: emit as a commented
        // block so the draft parses but the user must complete it.
        let commented = c.provider == "cargo";
        let mut block = if commented {
            format!(
                "[services.{name}]\nprovider = \"exec\"\ncommand = \"cargo run -p ???\"\ncwd = \"{cwd}\"\n# port =\n",
                name = c.name,
                cwd = c.cwd,
            )
        } else {
            format!(
                "[services.{name}]\nprovider = \"{provider}\"\nscript = \"{script}\"\ncwd = \"{cwd}\"\n# port =\n",
                name = c.name,
                provider = c.provider,
                script = c.script,
                cwd = c.cwd,
            )
        };
        if !c.note.is_empty() {
            block.push_str(&format!("# note: {}\n", c.note));
        }
        if commented {
            block = block
                .lines()
                .map(|l| format!("# {l}"))
                .collect::<Vec<_>>()
                .join("\n");
        }
        out.push_str(&block);
        out.push('\n');
    }

    out.push_str("[profiles]\nall = [");
    out.push_str(
        &candidates
            .iter()
            .filter(|c| c.provider != "cargo") // commented blocks aren't real yet
            .map(|c| format!("\"{}\"", c.name))
            .collect::<Vec<_>>()
            .join(", "),
    );
    out.push_str("]\n");

    if write {
        let path = root.join(".devforge/scenario.toml");
        if path.exists() {
            anyhow::bail!(
                "{} exists — refusing to clobber; edit it by hand or move it away",
                path.display()
            );
        }
        std::fs::create_dir_all(path.parent().expect("root has parent"))?;
        std::fs::write(&path, &out)?;
        println!("wrote {} ({} services)", path.display(), candidates.len());
        println!("check it, then: devforge-cli reload");
    } else {
        print!("{out}");
        println!("# dry run — pass --write to save to .devforge/scenario.toml");
    }
    Ok(())
}

/// Scan `root`: the dir itself, then one level of subdirectories
/// (npm/wrangler/cargo candidates). node_modules pruned.
fn scan(root: &Path) -> Vec<Candidate> {
    let mut found: BTreeMap<String, Candidate> = BTreeMap::new();
    scan_dir(root, Path::new(""), &mut found, 0);
    found.into_values().collect()
}

/// Depth 3: root + two subdir levels (covers the vite+wrangler split,
/// e.g. pview/client/web sits at depth 3).
fn scan_dir(dir: &Path, rel: &Path, found: &mut BTreeMap<String, Candidate>, level: usize) {
    if level > 3 || dir.file_name().is_some_and(|n| n == "node_modules") {
        return;
    }

    // package.json: prefer dev/start/serve scripts; wrangler.jsonc beside
    // it upgrades npm -> wrangler. A package dir is its own unit.
    let pkg = dir.join("package.json");
    if pkg.is_file()
        && let Ok(text) = std::fs::read_to_string(&pkg)
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
    {
        let scripts = json.get("scripts").and_then(|s| s.as_object());
        let pick = ["dev", "start", "serve"]
            .iter()
            .find(|k| scripts.is_some_and(|s| s.contains_key(**k)))
            .map(|k| k.to_string());
        let name = json
            .get("name")
            .and_then(|n| n.as_str())
            .map(sanitize_name)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| sanitize_name(&rel.to_string_lossy()));
        let is_wrangler = dir.join("wrangler.jsonc").is_file()
            || dir.join("wrangler.json").is_file()
            || scripts.is_some_and(|s| {
                s.values()
                    .any(|v| v.as_str().is_some_and(|v| v.contains("wrangler")))
            });
        if let Some(script) = pick {
            found.entry(name.clone()).or_insert(Candidate {
                name,
                cwd: rel.to_string_lossy().into_owned(),
                provider: if is_wrangler { "wrangler" } else { "npm" },
                script,
                note: if is_wrangler {
                    "wrangler config detected"
                } else {
                    ""
                },
            });
            return; // a runnable package dir is its own unit
        }
        // no runnable script here: keep scanning below
    }

    // Cargo.toml workspace below the root: cargo needs an explicit command —
    // surfaced as a candidate the user must fill in (comment in the draft).
    if dir.join("Cargo.toml").is_file() && level > 0 {
        let cname = format!("cargo_{}_cmd", sanitize_name(&rel.to_string_lossy()));
        found.entry(cname.clone()).or_insert(Candidate {
            name: cname,
            cwd: rel.to_string_lossy().into_owned(),
            provider: "cargo",
            script: String::new(),
            note: "cargo needs an explicit command — set provider=exec + command",
        });
    }

    // Recurse into plain, non-noise directories: no dotted dirs (.jj, .git),
    // no build/vendor trees, and never THROUGH a symlink (a linked-in tree —
    // nested checkout or vendored copy — is not this repo's service).
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.')
                || matches!(name.as_ref(), "node_modules" | "target" | "vendor" | "dist")
            {
                continue;
            }
            if entry.file_type().map(|t| t.is_symlink()).unwrap_or(true) {
                continue;
            }
            let sub = entry.path();
            if sub.is_dir() {
                scan_dir(&sub, &rel.join(entry.file_name()), found, level + 1);
            }
        }
    }
}

fn sanitize_name(s: &str) -> String {
    s.rsplit('/')
        .next()
        .unwrap_or(s)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
