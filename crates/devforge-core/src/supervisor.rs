//! Process supervision: PTY spawn, per-service state machine, process-group
//! stop (plan/spec.md "Engine" + "Service state machine"). One of the hydra
//! caps: no plugin ABI — the supervisor only knows argv + patterns.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tokio::sync::{Mutex, broadcast::Sender as EventSender, mpsc, watch};

use crate::config::ServiceSpec;
use crate::error::{EngineError, Result};
use crate::ipc::StreamEvent;
use crate::provider::ProviderKind;
use crate::state::{ServiceState, Transition, TransitionCause};
use crate::store::Store;

/// Grace period: TERM → (grace) → KILL.
pub const STOP_GRACE: Duration = Duration::from_secs(5);
/// Cancel-watch: `starting` that never reaches `up` fails after this.
pub const START_TIMEOUT: Duration = Duration::from_secs(30);
/// Compiling signal revert: with no further building lines in this window,
/// `compiling` goes back to `up`.
pub const COMPILING_IDLE: Duration = Duration::from_secs(3);

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Everything `spawn()` needs from the spec, resolved once in `start()`.
struct SpawnPlan {
    provider: ProviderKind,
    argv: Vec<String>,
    cwd: PathBuf,
    ready_when: Option<String>,
    timeout: Duration,
}

/// One live child: state + accounting for stop/exit handling.
struct Live {
    state: ServiceState,
    /// Terminal-finalization gate: once the exit watch or the start-watch
    /// timeout claims the run, no other task may transition it again — the
    /// late PTY line that used to resurrect a crashed service as `up` hits
    /// this flag and is dropped.
    finalized: bool,
    pid: i32,
    run_id: i64,
    /// Exit status, `None` until the reaper thread publishes it.
    exit: watch::Receiver<Option<i32>>,
    /// Last stdout line, ms epoch (spawn time if none yet) — feeds the
    /// watchdog's idle timer.
    last_log_ms: AtomicU64,
}

pub struct Supervisor {
    root: PathBuf,
    store: Arc<Store>,
    events: EventSender<StreamEvent>,
    live: Arc<Mutex<HashMap<String, Arc<Mutex<Live>>>>>,
}

impl Supervisor {
    pub fn new(root: PathBuf, store: Arc<Store>, events: EventSender<StreamEvent>) -> Self {
        Self {
            root,
            store,
            events,
            live: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Record + fan out one transition; the single place both happen.
    pub async fn transition(
        &self,
        service: &str,
        from: ServiceState,
        to: ServiceState,
        cause: TransitionCause,
    ) -> Result<()> {
        let t = Transition {
            service: service.into(),
            from,
            to,
            cause,
            at_unix_ms: now_ms(),
        };
        self.store.record_transition(&t).await?;
        let _ = self.events.send(StreamEvent::Transition(t));
        Ok(())
    }

    /// Live in-memory state; absent once reaped and finalized.
    pub async fn live_state(&self, service: &str) -> Option<ServiceState> {
        let live = self.live.lock().await;
        let handle = live.get(service)?;
        Some(handle.lock().await.state)
    }

    /// Snapshot of live states, merged over store rows by the caller.
    pub async fn snapshot(&self) -> Vec<(String, ServiceState)> {
        let map = self.live.lock().await;
        let mut out = Vec::new();
        for (name, handle) in map.iter() {
            out.push((name.clone(), handle.lock().await.state));
        }
        out
    }

    /// Start `name`; `Ok(false)` = already running (idempotent start).
    pub async fn start(&self, name: &str, spec: &ServiceSpec) -> Result<bool> {
        let provider = ProviderKind::from_spec(spec);
        let cwd = self.root.join(spec.cwd.as_deref().unwrap_or(""));
        provider.preflight(spec, &self.root)?; // fail fast, before any spawn
        let argv = provider.argv(spec, None).ok_or_else(|| EngineError::Ipc {
            message: format!("service `{name}` has neither `script` (npm) nor `command`"),
        })?;
        let plan = SpawnPlan {
            provider,
            argv,
            cwd,
            ready_when: spec.ready_when.clone(),
            timeout: self.timeout(spec),
        };

        // Claim the live slot BEFORE spawning. The check + insert are one
        // critical section, so two concurrent starts cannot both spawn
        // (double-start race); a failed spawn rolls the claim back below.
        let (exit_tx, exit_rx) = watch::channel(None::<i32>);
        let live = Arc::new(Mutex::new(Live {
            state: ServiceState::Starting,
            finalized: false,
            pid: 0,
            run_id: 0,
            exit: exit_rx,
            last_log_ms: AtomicU64::new(now_ms()),
        }));
        {
            let mut map = self.live.lock().await;
            if let Some(handle) = map.get(name)
                && !handle.lock().await.finalized
            {
                return Ok(false); // live run — idempotent start
            }
            map.insert(name.to_string(), live.clone());
        }

        self.transition(
            name,
            ServiceState::Idle,
            ServiceState::Starting,
            TransitionCause::UserRequest,
        )
        .await?;

        match self.spawn(name, &plan, live.clone(), exit_tx).await {
            Ok(()) => Ok(true),
            Err(e) => {
                // Roll back the claim; the spawn failure is terminal (there
                // is no process to exit, hence Crash with no exit code).
                let mut l = live.lock().await;
                l.finalized = true;
                l.state = ServiceState::Failed;
                transition_v(
                    &self.store,
                    &self.events,
                    name,
                    ServiceState::Starting,
                    ServiceState::Failed,
                    TransitionCause::Crash { exit_code: None },
                )
                .await;
                drop(l);
                self.remove_if_live(name, &live).await;
                Err(e)
            }
        }
    }

    /// Remove our run's map entry — never one a same-name restart claimed.
    async fn remove_if_live(&self, name: &str, live: &Arc<Mutex<Live>>) {
        let mut map = self.live.lock().await;
        if let Some(cur) = map.get(name)
            && Arc::ptr_eq(cur, live)
        {
            map.remove(name);
        }
    }

    async fn spawn(
        &self,
        name: &str,
        plan: &SpawnPlan,
        live: Arc<Mutex<Live>>,
        exit_tx: watch::Sender<Option<i32>>,
    ) -> Result<()> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io_err)?;

        let mut command = CommandBuilder::new(plan.argv[0].clone());
        for arg in &plan.argv[1..] {
            command.args([arg.clone()]);
        }
        command.cwd(&plan.cwd);
        command.env("TERM", "xterm-256color");
        let mut child = pair
            .slave
            .spawn_command(command)
            .map_err(|e| EngineError::Ipc {
                message: format!("spawn `{name}`: {e}"),
            })?;
        let pid = i32::try_from(child.process_id().unwrap_or(0)).unwrap_or(0);

        let run_id = self
            .store
            .record_run_start(
                name.to_string(),
                None,
                Some(pid),
                plan.cwd.display().to_string(),
                plan.argv.join(" "),
                now_ms(),
            )
            .await?;
        self.store
            .append_log(
                name.to_string(),
                format!("$ {}", plan.argv.join(" ")),
                now_ms(),
            )
            .await?;

        // PTY bytes → log lines → sqlite + state machine. Own thread, since
        // the reader is a plain std Read.
        let (line_tx, line_rx) = mpsc::unbounded_channel::<String>();
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| EngineError::Ipc {
                message: format!("pty reader: {e}"),
            })?;
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(reader);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                        if !trimmed.is_empty() && line_tx.send(trimmed).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        // Lines keep flowing through the cloned reader; dropping the master
        // lets EOF propagate once the child closes its slave end.
        drop(pair.master);

        // Blocking reap thread: publishes the exit code on the channel
        // `start()` created when it claimed the slot.
        std::thread::spawn(move || {
            let code = child.wait().ok().map(|s| s.exit_code() as i32);
            drop(child);
            let _ = exit_tx.send(code);
        });

        // Fill the claimed slot with the real pid + run row.
        {
            let mut l = live.lock().await;
            l.pid = pid;
            l.run_id = run_id;
        }

        self.spawn_line_consumer(
            name.to_owned(),
            plan.provider,
            line_rx,
            plan.ready_when.clone(),
            live.clone(),
        );
        self.spawn_exit_watch(name.to_owned(), live.clone());
        self.spawn_start_watch(name.to_owned(), live, plan.timeout);
        Ok(())
    }

    /// Log-line consumer: drains the PTY producer and runs the pattern state
    /// machine. Ends when the producer channel closes (child exit).
    fn spawn_line_consumer(
        &self,
        name: String,
        provider: ProviderKind,
        mut rx: mpsc::UnboundedReceiver<String>,
        ready_when: Option<String>,
        live: Arc<Mutex<Live>>,
    ) {
        let store = self.store.clone();
        let events = self.events.clone();
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                let ts = now_ms();
                let _ = store.append_log(name.clone(), line.clone(), ts).await;
                live.lock().await.last_log_ms.store(ts, Ordering::Relaxed);
                // Live log push (TUI/GPUI following panes).
                let _ = events.send(StreamEvent::LogLine {
                    service: name.clone(),
                    at: ts,
                    line: line.clone(),
                });
                // Patterns match on ANSI-stripped text (wrangler/vite slip
                // color codes mid-token: "Ready on \x1b[32mhttp"); the raw
                // line is what the sqlite log keeps.
                let plain = strip_ansi(&line);
                match line_match(&plain, provider, ready_when.as_deref()) {
                    Some(Signal::Ready { pattern }) => {
                        // Gated: a run the exit/start watch already finalized
                        // can never go `up` retroactively.
                        gated_transition(&live, &store, &events, &name, |s| {
                            (s == ServiceState::Starting).then_some((
                                ServiceState::Up,
                                TransitionCause::ProviderPattern { pattern },
                            ))
                        })
                        .await;
                    }
                    Some(Signal::Compiling { signal }) => {
                        let _ = events.send(StreamEvent::BuildSignal {
                            service: name.clone(),
                            signal: signal.clone(),
                        });
                        gated_transition(&live, &store, &events, &name, |s| {
                            (s == ServiceState::Up).then_some((
                                ServiceState::Compiling,
                                TransitionCause::ProviderPattern { pattern: signal },
                            ))
                        })
                        .await;
                        if live.lock().await.state == ServiceState::Compiling {
                            schedule_revert_up(
                                store.clone(),
                                events.clone(),
                                name.clone(),
                                live.clone(),
                            );
                        }
                    }
                    Some(Signal::Stable { signal }) => {
                        let _ = events.send(StreamEvent::BuildSignal {
                            service: name.clone(),
                            signal: signal.clone(),
                        });
                        gated_transition(&live, &store, &events, &name, |s| {
                            (s == ServiceState::Compiling).then_some((
                                ServiceState::Up,
                                TransitionCause::ProviderPattern { pattern: signal },
                            ))
                        })
                        .await;
                    }
                    Some(Signal::Failure { signal }) => {
                        let _ = events.send(StreamEvent::BuildSignal {
                            service: name.clone(),
                            signal,
                        });
                    }
                    None => {}
                }
            }
        });
    }

    /// Exit finalizer: closes the run out, lands the terminal state
    /// (`idle` after a stop, `failed` on a crash) and removes the live entry.
    /// All exit finalization lives here so it cannot double-run.
    fn spawn_exit_watch(&self, name: String, live: Arc<Mutex<Live>>) {
        let store = self.store.clone();
        let events = self.events.clone();
        let live_map = self.live.clone();
        tokio::spawn(async move {
            let (run_id, mut exit) = {
                let l = live.lock().await;
                (l.run_id, l.exit.clone())
            };
            // Wait for the reap (changed() also fires when the sender drops).
            while exit.changed().await.is_ok() && exit.borrow().is_none() {
                // keep waiting
            }
            let code = exit.borrow().as_ref().copied();

            // Claim terminal finalization: `finalized` flips under the run
            // lock before the terminal state is recorded, so a racing line
            // consumer can no longer land an `up` after the crash row, and
            // the start-watch timeout cannot double-finalize.
            {
                let mut l = live.lock().await;
                if l.finalized {
                    return; // start-watch timeout won
                }
                l.finalized = true;
                let state = l.state;
                let to = if state == ServiceState::Stopping || code == Some(0) {
                    ServiceState::Idle
                } else {
                    ServiceState::Failed
                };
                let cause = if state == ServiceState::Stopping {
                    TransitionCause::UserRequest
                } else if code == Some(0) {
                    TransitionCause::Exit { exit_code: 0 }
                } else {
                    TransitionCause::Crash { exit_code: code }
                };
                l.state = to;
                if state != to {
                    transition_v(&store, &events, &name, state, to, cause).await;
                }
            }
            let _ = store.record_run_end(run_id, now_ms(), code).await;
            // Remove our entry — never one a same-name restart claimed. The
            // state row is already terminal at this point, so anyone watching
            // the live map sees absence == final.
            let mut map = live_map.lock().await;
            if let Some(cur) = map.get(&name)
                && Arc::ptr_eq(cur, &live)
            {
                map.remove(&name);
            }
        });
    }

    /// Readiness timeout: per-service `start_timeout` secs, else 30s
    /// ([`START_TIMEOUT`]).
    fn timeout(&self, spec: &ServiceSpec) -> Duration {
        spec.start_timeout
            .map(Duration::from_secs)
            .unwrap_or(START_TIMEOUT)
    }

    /// Cancel-watch: `starting` never reaching `up` fails after the timeout,
    /// with the process group killed. Claims the same `finalized` gate the
    /// exit watch uses, so exactly one of the two finalizers runs.
    fn spawn_start_watch(&self, name: String, live: Arc<Mutex<Live>>, timeout: Duration) {
        let store = self.store.clone();
        let events = self.events.clone();
        let live_map = self.live.clone();
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let (pid, run_id) = {
                let mut l = live.lock().await;
                if l.finalized || l.state != ServiceState::Starting {
                    return; // reaped, or reached `up` before the deadline
                }
                l.finalized = true;
                l.state = ServiceState::Failed;
                transition_v(
                    &store,
                    &events,
                    &name,
                    ServiceState::Starting,
                    ServiceState::Failed,
                    TransitionCause::Timeout,
                )
                .await;
                (l.pid, l.run_id)
            };
            group_kill(pid, libc::SIGKILL);
            let _ = store.record_run_end(run_id, now_ms(), None).await;
            let mut map = live_map.lock().await;
            if let Some(cur) = map.get(&name)
                && Arc::ptr_eq(cur, &live)
            {
                map.remove(&name);
            }
        });
    }

    /// Stop a service: record `stopping`, TERM the process group, grace wait,
    /// then KILL. `Ok(false)` when the service is not running.
    pub async fn stop(&self, name: &str) -> Result<bool> {
        let Some(live) = self.live.lock().await.get(name).cloned() else {
            return Ok(false);
        };
        let pid = {
            let l = live.lock().await;
            if l.finalized {
                return Ok(false); // terminal, map removal imminent
            }
            if l.state == ServiceState::Stopping {
                return Ok(true);
            }
            l.pid
        };
        if !gated_transition(&live, &self.store, &self.events, name, |_| {
            Some((ServiceState::Stopping, TransitionCause::UserRequest))
        })
        .await
        {
            return Ok(false); // finalized in the window between the two checks
        }
        group_kill(pid, libc::SIGTERM);
        // The exit finalizer removes the live entry when the child is reaped.
        if !self.wait_reaped(name, STOP_GRACE).await {
            group_kill(pid, libc::SIGKILL);
            self.wait_reaped(name, Duration::from_secs(5)).await;
        }
        Ok(true)
    }

    /// True once the live entry for `name` disappears (finalization done).
    async fn wait_reaped(&self, name: &str, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if !self.live.lock().await.contains_key(name) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        !self.live.lock().await.contains_key(name)
    }

    /// Last stdout-activity stamp for a live service (watchdog idle timer).
    pub async fn last_log_ms(&self, name: &str) -> Option<u64> {
        let live = self.live.lock().await.get(name).cloned()?;
        Some(live.lock().await.last_log_ms.load(Ordering::Relaxed))
    }

    pub async fn stop_all(&self) -> Result<()> {
        let names: Vec<String> = self.live.lock().await.keys().cloned().collect();
        for name in names {
            self.stop(&name).await?;
        }
        Ok(())
    }
}

fn group_kill(pid: i32, sig: i32) {
    unsafe {
        if libc::kill(-pid, sig) != 0 {
            libc::kill(pid, sig);
        }
    }
}

fn io_err(e: impl std::fmt::Display) -> EngineError {
    EngineError::Ipc {
        message: e.to_string(),
    }
}

#[derive(Debug, PartialEq)]
enum Signal {
    Ready { pattern: String },
    Compiling { signal: String },
    Failure { signal: String },
    Stable { signal: String },
}

/// Provider-pattern signal classification (v1: pattern heuristics only).
/// An explicit `ready_when` always wins over the provider defaults. Failure
/// patterns emit `Failure` signals only — actual `failed` transitions come
/// from the (nonzero) exit, keeping the state machine honest.
fn line_match(line: &str, provider: ProviderKind, ready_when: Option<&str>) -> Option<Signal> {
    if let Some(pattern) = ready_when.filter(|p| line.contains(p)) {
        return Some(Signal::Ready {
            pattern: pattern.to_string(),
        });
    }
    match provider {
        ProviderKind::Npm => {
            // vite is the npm dev server of record here
            if line.contains("ready in") {
                return Some(Signal::Ready {
                    pattern: "ready in (vite)".into(),
                });
            }
            if line.contains("error during build") || line.contains("Internal server error") {
                return Some(Signal::Failure {
                    signal: "vite build error".into(),
                });
            }
            if line.contains("hmr update") {
                return Some(Signal::Compiling {
                    signal: "vite hmr".into(),
                });
            }
            None
        }
        ProviderKind::Wrangler => {
            if line.contains("Ready on http") {
                return Some(Signal::Ready {
                    pattern: "Ready on http (wrangler)".into(),
                });
            }
            let lower = line.to_ascii_lowercase();
            if lower.contains("watching for file changes") {
                return Some(Signal::Compiling {
                    signal: "wrangler reload".into(),
                });
            }
            None
        }
        ProviderKind::Cargo => {
            if line.starts_with("error[") || line.starts_with("error:") {
                return Some(Signal::Failure {
                    signal: "cargo compile error".into(),
                });
            }
            if line.starts_with("Compiling ") {
                return Some(Signal::Compiling {
                    signal: "cargo compiling".into(),
                });
            }
            if line.starts_with("Finished ") {
                return Some(Signal::Stable {
                    signal: "cargo finished".into(),
                });
            }
            None
        }
        ProviderKind::Exec => None,
    }
}

/// Revert `compiling → up` after the idle window if nothing re-entered.
fn schedule_revert_up(
    store: Arc<Store>,
    events: EventSender<StreamEvent>,
    name: String,
    live: Arc<Mutex<Live>>,
) {
    tokio::spawn(async move {
        tokio::time::sleep(COMPILING_IDLE).await;
        gated_transition(&live, &store, &events, &name, |s| {
            (s == ServiceState::Compiling).then_some((ServiceState::Up, TransitionCause::Timeout))
        })
        .await;
    });
}

async fn transition_v(
    store: &Arc<Store>,
    events: &EventSender<StreamEvent>,
    name: &str,
    from: ServiceState,
    to: ServiceState,
    cause: TransitionCause,
) {
    let t = Transition {
        service: name.into(),
        from,
        to,
        cause,
        at_unix_ms: now_ms(),
    };
    if let Err(e) = store.record_transition(&t).await {
        tracing::warn!("transition record failed: {e}");
    }
    let _ = events.send(StreamEvent::Transition(t));
}

/// Gated live transition — the terminal-finalization gate. Claims and records
/// one transition atomically: the run lock is held across the sqlite write so
/// the recorded order matches the in-memory order, and the `finalized` check
/// makes a terminal run immune to everything else (late PTY lines, stop
/// requests, revert timers). Returns true when the transition fired.
async fn gated_transition(
    live: &Arc<Mutex<Live>>,
    store: &Arc<Store>,
    events: &EventSender<StreamEvent>,
    name: &str,
    pred: impl FnOnce(ServiceState) -> Option<(ServiceState, TransitionCause)>,
) -> bool {
    let mut l = live.lock().await;
    if l.finalized {
        return false;
    }
    let Some((to, cause)) = pred(l.state) else {
        return false;
    };
    let from = l.state;
    l.state = to;
    transition_v(store, events, name, from, to, cause).await;
    true
}

/// Strip CSI/ANSI escape sequences: `ESC [ ... <letter>` (colors, cursor
/// moves) so provider patterns can't be defeated by mid-token codes.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            // consume through the terminating letter
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m2(provider: ProviderKind, line: &str) -> Option<Signal> {
        line_match(line, provider, None)
    }
    fn m(provider: ProviderKind, line: &str, ready: Option<&str>) -> Option<Signal> {
        line_match(line, provider, ready)
    }

    #[test]
    fn explicit_ready_pattern_wins() {
        assert!(m(ProviderKind::Exec, "listening on 9000", Some("listening")).is_some());
        assert_eq!(m(ProviderKind::Exec, "listening", Some("ready")), None);
    }

    #[test]
    fn npm_vite_patterns() {
        assert!(matches!(
            m(ProviderKind::Npm, "  ➜  Local:  ready in 300 ms", None),
            Some(Signal::Ready { .. })
        ));
        assert!(matches!(
            m(ProviderKind::Npm, "hmr update /src/main.ts", None),
            Some(Signal::Compiling { .. })
        ));
        assert!(matches!(
            m(ProviderKind::Npm, "error during build:", None),
            Some(Signal::Failure { .. })
        ));
    }

    #[test]
    fn wrangler_patterns() {
        assert!(matches!(
            m(
                ProviderKind::Wrangler,
                "Ready on http://127.0.0.1:8787",
                None
            ),
            Some(Signal::Ready { .. })
        ));
        assert!(matches!(
            m(ProviderKind::Wrangler, "Watching for file changes...", None),
            Some(Signal::Compiling { .. })
        ));
    }

    #[test]
    fn ansi_does_not_hide_patterns() {
        // wrangler v4 wraps its ready line in color codes mid-token
        let colored =
            "\u{1b}[32m[wrangler:info]\u{1b}[39m Ready on \u{1b}[32mhttp://0.0.0.0:8788\u{1b}[39m";
        assert_eq!(
            strip_ansi(colored),
            "[wrangler:info] Ready on http://0.0.0.0:8788"
        );
        assert!(matches!(
            m(ProviderKind::Wrangler, &strip_ansi(colored), None),
            Some(Signal::Ready { .. })
        ));
    }

    #[test]
    fn cargo_finished_is_stable() {
        assert!(matches!(
            m2(ProviderKind::Cargo, "Finished dev [unoptimized] target(s)"),
            Some(Signal::Stable { .. })
        ));
    }

    #[test]
    fn cargo_patterns() {
        assert!(matches!(
            m(ProviderKind::Cargo, "Compiling devforge-core v0.1.0", None),
            Some(Signal::Compiling { .. })
        ));
        assert!(matches!(
            m(ProviderKind::Cargo, "error[E0432]: unresolved import", None),
            Some(Signal::Failure { .. })
        ));
        assert!(matches!(
            m(ProviderKind::Cargo, "Finished dev profile", None),
            Some(Signal::Stable { .. })
        ));
    }
}
