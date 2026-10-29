//! devforge-tui: ratatui front-end. Pure IPC client — verbs + state stream
//! over the daemon socket. Nothing here touches engine internals.

use std::collections::HashMap;
use std::io::{self, Stdout};
use std::path::Path;

use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers,
};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph};
use tokio::sync::mpsc;

use devforge_core::client::{Client, Logs, ScenarioStatus};
use devforge_core::ipc::{Reply, StreamEvent, Verb};
use devforge_core::state::ServiceState;

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error("terminal io: {0}")]
    Io(#[from] io::Error),
    #[error("engine socket: {0}")]
    Engine(String),
}

fn status_name(state: ServiceState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{state:?}"))
}

#[derive(Clone)]
pub struct LogPane {
    /// Lines, oldest first. `(at, text)` — `at` anchors backward paging.
    pub lines: Vec<(u64, String)>,
    /// Older rows may exist in the store.
    pub has_more: bool,
    /// Follow the bottom (stream appends scroll the view).
    pub follow: bool,
    /// Lines pinned off the top of the viewport once `follow` is false.
    pub scroll: usize,
    /// A page has been fetched at least once (don't refetch empty history).
    pub loaded: bool,
}

impl Default for LogPane {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            has_more: false,
            follow: true,
            scroll: 0,
            loaded: false,
        }
    }
}

/// Everything the UI renders; updated from the IPC state stream.
pub struct TuiModel {
    pub profile: String,
    pub profiles: Vec<String>,
    pub profiles_idx: usize,
    /// Profile selected for the *next* start (`a`); corresponds to the cycle.
    pub queued_profile: Option<String>,
    pub services: Vec<ServiceRow>,
    pub jobs: Vec<JobRow>,
    /// One cursor over the combined services+jobs list (`rows()` order).
    pub selected: usize,
    pub quit: bool,
    pub logs: HashMap<String, LogPane>,
    pub message: Option<String>,
    /// Which pane owns the navigation keys (Tab toggles).
    pub focus: Focus,
    /// How many lines fit in the logs pane (updated each draw).
    pub viewport: usize,
    /// How wide of a page the lazy backward loader fetches.
    pub log_page: usize,
    /// Active modal overlay, if any; eats all keys except its own.
    pub overlay: Option<Overlay>,
}

#[derive(Clone)]
pub struct ServiceRow {
    pub name: String,
    pub port: Option<u16>,
    pub state: ServiceState,
}

#[derive(Clone)]
pub struct JobRow {
    pub name: String,
    pub stale: bool,
}

/// Combined rows in cursor order.
#[derive(Clone)]
pub enum Row {
    Service(ServiceRow),
    Job(JobRow),
}

/// Which half owns the j/k keys and other nav.
#[derive(Clone, Copy, PartialEq)]
pub enum Focus {
    Services,
    Logs,
}

/// Modal overlays drawn last; every overlay closes with Esc (plan/ui.md §2).
#[derive(Clone)]
pub enum Overlay {
    Help,
    /// `s`/`x`/`r` confirm via modal instead of firing.
    Confirm {
        action: ConfirmAction,
        target: String,
    },
}

#[derive(Clone, Copy)]
pub enum ConfirmAction {
    Start,
    Stop,
    Restart,
}

impl ConfirmAction {
    fn label(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
}

impl Default for TuiModel {
    fn default() -> Self {
        Self {
            profile: "—".into(),
            profiles: Vec::new(),
            profiles_idx: 0,
            queued_profile: None,
            services: Vec::new(),
            jobs: Vec::new(),
            selected: 0,
            quit: false,
            logs: HashMap::new(),
            message: None,
            focus: Focus::Services,
            viewport: 20,
            log_page: 200,
            overlay: None,
        }
    }
}

impl TuiModel {
    fn rows(&self) -> Vec<Row> {
        self.services
            .iter()
            .map(|s| Row::Service(s.clone()))
            .chain(self.jobs.iter().map(|j| Row::Job(j.clone())))
            .collect()
    }

    /// Cycle the queued (next-start) profile; returns the chosen name.
    fn cycle_profile(&mut self, forward: bool) -> Option<String> {
        if self.profiles.is_empty() {
            return None;
        }
        let n = self.profiles.len();
        self.profiles_idx = if forward {
            (self.profiles_idx + 1) % n
        } else {
            (self.profiles_idx + n - 1) % n
        };
        let name = self.profiles[self.profiles_idx].clone();
        self.queued_profile = Some(name.clone());
        Some(name)
    }

    fn apply_status(&mut self, status: ScenarioStatus) {
        self.profile = status
            .profile
            .unwrap_or_else(|| format!("none [{}]", status.name));
        self.profiles = status.profiles.clone();
        if self.profiles_idx >= self.profiles.len() {
            self.profiles_idx = 0;
        }
        self.services = status
            .services
            .into_iter()
            .map(|s| ServiceRow {
                name: s.name.clone(),
                port: s.port,
                state: s.state,
            })
            .collect();
        self.jobs = status
            .jobs
            .into_iter()
            .map(|j| JobRow {
                name: j.name,
                stale: j.stale,
            })
            .collect();
        self.selected = self.selected.min(self.rows().len().saturating_sub(1));
    }

    fn apply_stream(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::Transition(t) => {
                if let Some(row) = self.services.iter_mut().find(|s| s.name == t.service) {
                    row.state = t.to;
                }
            }
            StreamEvent::LogLine { service, at, line } => {
                let pane = self.logs.entry(service).or_default();
                pane.lines.push((at, line));
                self.trim_logs();
            }
            StreamEvent::BuildSignal { service, signal } => {
                let pane = self.logs.entry(service).or_default();
                pane.lines.push((0, signal));
                self.trim_logs();
            }
        }
    }

    /// Cap buffer size; pulled lines leave the FRONT (oldest), so any
    /// pinned-off-top scroll offset shrinks with them. Viewer semantics:
    /// pinned view shows the same content unless history is trimmed away.
    fn trim_logs(&mut self) {
        const MAX: usize = 2000;
        for pane in self.logs.values_mut() {
            if pane.lines.len() > MAX {
                let dropped = pane.lines.len() - MAX;
                pane.lines.drain(..dropped);
                pane.scroll = pane.scroll.saturating_sub(dropped);
                pane.has_more = true;
            }
        }
    }
}

/// Run the TUI against the daemon socket at `socket_path` (see DEVFORGE_SOCKET).
pub async fn run(socket_path: &Path) -> Result<(), TuiError> {
    if let Err(e) = Client::connect(socket_path).await {
        devforge_core::ipc::spawn_detached_daemon(Path::new(".")).map_err(|why| {
            TuiError::Engine(format!(
                "no daemon on {} ({e}) and spawn failed: {why}",
                socket_path.display()
            ))
        })?;
        // Poll by *connecting*, not by checking the file: a stale socket file
        // from a killed daemon exists but refuses connections (and the fresh
        // daemon needs a beat to open sqlite and bind).
        for _ in 0..50 {
            if Client::connect(socket_path).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    let mut client = Client::connect(socket_path)
        .await
        .map_err(|_| TuiError::Engine(format!(
            "spawned the daemon, but {} is still not answering after ~10s (see .devforge/daemon.log)",
            socket_path.display()
        )))?;

    // Stream events arrive on their own connection.
    let (net_tx, mut net_rx) = mpsc::unbounded_channel();
    let sub_socket = socket_path.to_path_buf();
    tokio::spawn(async move {
        // Result intentionally ignored: errors surface when the daemon leaves.
        let _ = Client::subscribe(sub_socket, net_tx).await;
    });

    let mut model = TuiModel::default();
    match client.status().await {
        Ok(status) => model.apply_status(status),
        Err(e) => model.message = Some(format!("status: {e}")),
    }
    // Blank scenario (no scenario.toml where the daemon booted) ⇒ say so in
    // the toast instead of rendering a silently empty list.
    if model.services.is_empty() {
        model.message =
            Some("no services in the loaded scenario — the daemon reads .devforge/scenario.toml or dev-scenario.toml in the repo root; edit and run devforge-cli reload".to_string());
    }

    let mut terminal = setup()?;
    let res = event_loop(&mut terminal, &mut model, &mut client, &mut net_rx).await;
    teardown()?;
    res
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    model: &mut TuiModel,
    client: &mut Client,
    net_rx: &mut mpsc::UnboundedReceiver<StreamEvent>,
) -> Result<(), TuiError> {
    while !model.quit {
        if let Ok(size) = terminal.size() {
            // logs pane rows: right half, borders + toast allowance
            model.viewport = size.height.saturating_sub(5).max(1) as usize;
        }

        // default log load: a service pane opens with the medium tail
        if let Some(Row::Service(row)) = model.rows().get(model.selected).cloned()
            && !model.logs.get(&row.name).is_some_and(|p| p.loaded)
        {
            load_pane(model, client, &row.name, model.log_page, None).await;
        }

        terminal.draw(|f| ui(f, model))?;

        if event::poll(std::time::Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            handle_key(model, client, key).await;
        }

        while let Ok(event) = net_rx.try_recv() {
            model.apply_stream(event);
        }
    }
    Ok(())
}

async fn handle_key(model: &mut TuiModel, client: &mut Client, key: crossterm::event::KeyEvent) {
    // An open overlay eats all keys except its own; Esc always closes.
    if model.overlay.is_some() {
        match key.code {
            KeyCode::Esc => model.overlay = None,
            KeyCode::Char('y' | 'Y') | KeyCode::Enter
                if matches!(model.overlay, Some(Overlay::Confirm { .. })) =>
            {
                if let Some(Overlay::Confirm { action, target }) = model.overlay.take() {
                    run_service_action(model, client, action, target).await;
                }
            }
            KeyCode::Char('n' | 'N') if matches!(model.overlay, Some(Overlay::Confirm { .. })) => {
                model.overlay = None;
            }
            KeyCode::Char('?') if matches!(model.overlay, Some(Overlay::Help)) => {
                model.overlay = None;
            }
            KeyCode::Char('q' | 'c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                model.quit = true;
            }
            _ => {}
        }
        return;
    }

    match key.code {
        KeyCode::Char('q' | 'c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            model.quit = true
        }
        KeyCode::Char('q') => model.quit = true,
        KeyCode::Tab => {
            model.focus = if model.focus == Focus::Services {
                Focus::Logs
            } else {
                Focus::Services
            };
            model.message = None;
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if model.focus == Focus::Logs {
                if let Some((name, before)) = scroll_logs(model, 1, 1) {
                    load_older(model, client, &name, model.log_page.max(1) as u64, before).await;
                }
            } else {
                model.selected = (model.selected + 1).min(model.rows().len().saturating_sub(1))
            }
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if model.focus == Focus::Logs {
                if let Some((name, before)) = scroll_logs(model, -1, 1) {
                    load_older(model, client, &name, model.log_page.max(1) as u64, before).await;
                }
            } else {
                model.selected = model.selected.saturating_sub(1)
            }
        }
        KeyCode::Char('f') => {
            if let Some(Row::Service(row)) = model.rows().get(model.selected).cloned() {
                let pane = model.logs.entry(row.name.clone()).or_default();
                if pane.follow {
                    // pin the bottom viewport where follow was pointing
                    pane.follow = false;
                    pane.scroll = pane.lines.len().saturating_sub(model.viewport.max(1));
                    model.message = Some("unfollow (f or End to re-follow)".into());
                } else {
                    pane.follow = true;
                    pane.scroll = 0;
                    model.message = Some("follow".into());
                }
            }
        }
        KeyCode::Char('L') => {
            if let Some(Row::Service(row)) = model.rows().get(model.selected).cloned() {
                load_pane(model, client, &row.name, model.log_page, None).await;
            }
        }
        KeyCode::PageUp => {
            if let Some((name, before)) = scroll_logs(model, -1, model.viewport.max(1)) {
                load_older(model, client, &name, model.log_page.max(1) as u64, before).await;
            }
        }
        KeyCode::PageDown => {
            scroll_logs(model, 1, model.viewport.max(1));
        }
        KeyCode::Home | KeyCode::End => {
            let Some(Row::Service(row)) = model.rows().get(model.selected).cloned() else {
                return;
            };
            let pane = model.logs.entry(row.name.clone()).or_default();
            if key.code == KeyCode::End {
                pane.follow = true;
                pane.scroll = 0;
            } else {
                pane.follow = false;
                pane.scroll = 0;
            }
        }
        key @ (KeyCode::Char('s') | KeyCode::Char('x') | KeyCode::Char('r')) => {
            let Some(Row::Service(row)) = model.rows().get(model.selected).cloned() else {
                return;
            };
            let action = if key == KeyCode::Char('s') {
                ConfirmAction::Start
            } else if key == KeyCode::Char('x') {
                ConfirmAction::Stop
            } else {
                ConfirmAction::Restart
            };
            model.overlay = Some(Overlay::Confirm {
                action,
                target: row.name,
            });
        }
        KeyCode::Char('?') => model.overlay = Some(Overlay::Help),
        KeyCode::Char('u') => {
            if let Some(Row::Job(j)) = model.rows().get(model.selected).cloned() {
                match client.run_job(&j.name).await {
                    Ok(job) => {
                        let exit = job
                            .exit_code
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "signal".into());
                        let head = format!(
                            "{}: exit {} ({})",
                            j.name,
                            exit,
                            if job.success { "ok" } else { "FAILED" }
                        );
                        let pane = model.logs.entry(j.name.clone()).or_default();
                        let at = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64;
                        pane.lines.extend(job.tail.into_iter().map(|l| (at, l)));
                        pane.loaded = true;
                        model.message = Some(head);
                    }
                    Err(e) => model.message = Some(format!("run: {e}")),
                }
            }
        }
        KeyCode::Char('p') | KeyCode::Char('P') => {
            if let Some(p) = model.cycle_profile(key.code == KeyCode::Char('p')) {
                model.message = Some(format!("profile selected: {p}"));
            } else {
                model.message = Some("no profiles defined in the scenario".into());
            }
        }
        KeyCode::Char('a') => {
            let profile = model.queued_profile.clone();
            match client.call(&Verb::ScenarioStart { profile }).await {
                Reply::Ok(v) => {
                    let mut msg = format!("started {:?}", v["started"]);
                    if let Some(warns) = v["warnings"].as_array()
                        && !warns.is_empty()
                    {
                        msg.push_str(" — ");
                        msg.push_str(
                            &warns
                                .iter()
                                .filter_map(|w| w.as_str())
                                .collect::<Vec<_>>()
                                .join("; "),
                        );
                    }
                    if let Some(errs) = v["errors"].as_array()
                        && !errs.is_empty()
                    {
                        msg.push_str(" !! ");
                        msg.push_str(
                            &errs
                                .iter()
                                .filter_map(|e| e.as_str())
                                .collect::<Vec<_>>()
                                .join("; "),
                        );
                    }
                    model.message = Some(msg);
                }
                Reply::Err { message } => model.message = Some(message),
            }
        }
        _ => {}
    }
}

/// Fire a confirmed service verb; reply errors become the toast message.
async fn run_service_action(
    model: &mut TuiModel,
    client: &mut Client,
    action: ConfirmAction,
    name: String,
) {
    let verb = match action {
        ConfirmAction::Start => Verb::ServiceStart {
            name,
            wait_for_ready: None,
        },
        ConfirmAction::Stop => Verb::ServiceStop { name },
        ConfirmAction::Restart => Verb::ServiceRestart { name },
    };
    match client.call(&verb).await {
        Reply::Ok(_) => model.message = None,
        Reply::Err { message } => model.message = Some(message),
    }
}

/// Scroll the focused service's log pane (`dir: +1` down, `-1` up, by `n`
/// lines). One model throughout: `scroll` is a scrollTop (lines pinned off
/// the TOP of the buffer; the render window is `lines[scroll..scroll+V]`)
/// and `follow` means the window sits at the buffer bottom. Scrolling up
/// from follow pins the bottom viewport first; down from follow is a no-op
/// (nothing below the buffer). Returns the paging input when the pinned
/// view reached the top of loaded history and older rows exist in the
/// engine (older pages PREPEND, so paging is only ever needed at the top).
fn scroll_logs(model: &mut TuiModel, dir: isize, n: usize) -> Option<(String, u64)> {
    let Some(Row::Service(row)) = model.rows().get(model.selected).cloned() else {
        return None;
    };
    let down = dir > 0;
    let (need_older, before) = {
        let pane = model.logs.entry(row.name.clone()).or_default();
        if down && pane.follow {
            return None; // already showing the bottom of the buffer
        }
        if pane.follow {
            // pin where follow was pointing, then move from there
            pane.follow = false;
            pane.scroll = pane.lines.len().saturating_sub(model.viewport.max(1));
        }
        let max = pane.lines.len().saturating_sub(model.viewport.max(1));
        if down {
            pane.scroll = (pane.scroll + n).min(max);
            (false, None)
        } else {
            pane.scroll = pane.scroll.saturating_sub(n);
            (
                pane.has_more && pane.scroll == 0,
                pane.lines.first().map(|(at, _)| *at),
            )
        }
    };
    if need_older {
        before.map(|b| (row.name.clone(), b))
    } else {
        None
    }
}

fn ui(f: &mut ratatui::Frame, model: &TuiModel) {
    // Diff-based backends keep stale glyphs wherever the previous frame
    // wrote but this one doesn't; blank the whole surface first.
    f.render_widget(ratatui::widgets::Clear, f.area());

    let [left, right] =
        Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
            .areas(f.area());
    let [left_main, _bar] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(left);
    let [right_logs, right_msg] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).areas(right);

    let rows = model.rows();
    let items: Vec<ListItem> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let selected = i == model.selected;
            let style = |fg: Color| {
                Style::default().fg(fg).add_modifier(if selected {
                    Modifier::REVERSED | Modifier::BOLD
                } else {
                    Modifier::empty()
                })
            };
            match row {
                Row::Service(s) => ListItem::new(Line::styled(
                    format!(
                        "{:>14}  {:>3}  {}",
                        status_name(s.state),
                        s.port.map(|p| format!(":{p}")).unwrap_or_default(),
                        s.name,
                    ),
                    style(dot_color(s.state)),
                )),
                Row::Job(j) => {
                    if i > 0 && !matches!(rows[i - 1], Row::Job(_)) {
                        // divider row before the jobs section
                        return ListItem::new(Line::from("─".repeat(30)));
                    }
                    let fg = if j.stale { Color::Red } else { Color::Green };
                    let badge = if j.stale { " STALE" } else { "" };
                    ListItem::new(Line::styled(
                        format!("{:>14}  {:>3}  {}{}", "run", "", j.name, badge),
                        style(fg),
                    ))
                }
            }
        })
        .collect();

    let services_block = Block::new()
        .borders(Borders::ALL)
        .title("services")
        .border_style(if model.focus == Focus::Services {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default()
        });
    f.render_widget(List::new(items).block(services_block), left_main);

    let selected = model.rows().get(model.selected).cloned();
    let service_name = match &selected {
        Some(Row::Service(s)) => Some(s.name.clone()),
        Some(Row::Job(j)) => Some(j.name.clone()),
        None => None,
    };
    let log_title = service_name
        .as_ref()
        .map(|n| format!("logs — {n}"))
        .unwrap_or_else(|| "logs".into());
    let (window, hint): (Vec<(u64, String)>, Option<String>) = service_name
        .as_ref()
        .and_then(|n| model.logs.get(n))
        .map(|pane| {
            let lh = pane.lines.len();
            if pane.follow {
                let start = lh.saturating_sub(model.viewport);
                (pane.lines[start..].to_vec(), None)
            } else {
                let start = pane.scroll.min(lh);
                let end = (start + model.viewport).min(lh);
                let more = if pane.has_more {
                    "has older"
                } else {
                    "top of history"
                };
                (
                    pane.lines[start..end].to_vec(),
                    Some(format!(
                        "pinned ↑ {start}-{end}/{lh} · {more} · End re-follows"
                    )),
                )
            }
        })
        .unwrap_or_else(|| {
            (
                vec![(
                    0,
                    service_name
                        .map(|_| "loading…".to_string())
                        .unwrap_or_else(|| "select a service".to_string()),
                )],
                None,
            )
        });
    let log_text: Vec<Line> = window
        .iter()
        .map(|(_, l)| Line::from(devforge_core::supervisor::strip_ansi(l)))
        .collect();
    let title = match hint {
        Some(h) => format!("{log_title}  [{h}]"),
        None => log_title,
    };
    let logs_block = Block::new()
        .borders(Borders::ALL)
        .title(title)
        .border_style(if model.focus == Focus::Logs {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default()
        });
    f.render_widget(Paragraph::new(log_text).block(logs_block), right_logs);

    if let Some(message) = &model.message {
        f.render_widget(
            Paragraph::new(message.clone()).style(Style::default().fg(Color::Red)),
            right_msg,
        );
    }

    let bar = Paragraph::new(format!(
        " profile: {} | next: {}  (Tab focus, j/k scroll/select, PgUp/PgDn f follow, s/x/r, L logs, u run, p profile, a start, ? help, q quit)",
        model.profile,
        model.queued_profile.as_deref().unwrap_or("default")
    ));
    f.render_widget(bar, _bar);

    // Overlays draw last, centered, over a cleared patch.
    match &model.overlay {
        Some(Overlay::Help) => draw_help(f),
        Some(Overlay::Confirm { action, target }) => draw_confirm(f, *action, target),
        None => {}
    }
}

/// A centered patch of the given size, clamped to the frame.
fn centered(f: &ratatui::Frame, width: u16, height: u16) -> Rect {
    let area = f.area();
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width: width.min(area.width),
        height: height.min(area.height),
    }
}

/// Key map per plan/ui.md §3.3; keys in yellow, descriptions muted.
fn draw_help(f: &mut ratatui::Frame) {
    let rows: &[(&str, &str)] = &[
        ("j/k / arrows", "select service"),
        ("tab", "focus services / logs"),
        ("j/k (logs)", "scroll log line-wise"),
        ("PgUp/PgDn", "page log; Home top; End re-follow"),
        ("f", "follow / unfollow log tail"),
        ("s / x / r", "start / stop / restart (confirm)"),
        ("u", "run selected job"),
        ("L", "re-tail selected service's log"),
        ("p / P", "cycle profile (queued for next start)"),
        ("a", "start scenario (queued profile)"),
        ("?", "help"),
        ("q / Ctrl-c", "quit"),
    ];
    let width = rows
        .iter()
        .map(|(k, d)| k.len() + d.len() + 6)
        .max()
        .unwrap_or(40) as u16;
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!("  {k:<16}"), Style::default().fg(Color::Yellow)),
                Span::styled(*d, Style::default().fg(Color::DarkGray)),
            ])
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).block(
            Block::new()
                .borders(Borders::ALL)
                .title("help")
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        centered(f, width.max(24), rows.len() as u16 + 2),
    );
}

/// Confirm modal for s/x/r (plan/ui.md §2); y/Enter fires, n/Esc cancels.
fn draw_confirm(f: &mut ratatui::Frame, action: ConfirmAction, target: &str) {
    let lines = vec![
        Line::from(format!("  {} {target}?", action.label())),
        Line::from(""),
        Line::from(vec![
            Span::styled("  y/Enter", Style::default().fg(Color::Yellow)),
            Span::styled(" confirm · ", Style::default().fg(Color::DarkGray)),
            Span::styled("n/Esc", Style::default().fg(Color::Yellow)),
            Span::styled(" cancel", Style::default().fg(Color::DarkGray)),
        ]),
    ];
    f.render_widget(
        Paragraph::new(lines).block(
            Block::new()
                .borders(Borders::ALL)
                .title("confirm")
                .border_style(Style::default().fg(Color::Yellow)),
        ),
        centered(f, 40, 5),
    );
}

fn dot_color(state: ServiceState) -> Color {
    match state {
        ServiceState::Idle => Color::Gray,
        ServiceState::Starting | ServiceState::Compiling => Color::Yellow,
        ServiceState::Up => Color::Green,
        ServiceState::Failed => Color::Red,
        ServiceState::Stopping => Color::DarkGray,
    }
}

fn setup() -> Result<Terminal<CrosstermBackend<Stdout>>, TuiError> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    crossterm::execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;

    // Panics otherwise leave the tty raw/alternate-screen frozen. Restore
    // best-effort, then defer to the default hook (still prints + aborts).
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = crossterm::execute!(
            io::stdout(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableBracketedPaste
        );
        default(info);
    }));

    Ok(Terminal::new(CrosstermBackend::new(stdout))?)
}

fn teardown() -> Result<(), TuiError> {
    crossterm::execute!(
        io::stdout(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    )?;
    disable_raw_mode()?;
    Ok(())
}

/// Put an engine page into the pane: an empty pane gets the latest page and
/// follows the bottom; a non-empty pane prepends (same anchor rule as the
/// lazy loader).
async fn load_pane(
    model: &mut TuiModel,
    client: &mut Client,
    name: &str,
    limit: usize,
    before: Option<u64>,
) {
    let Ok(Logs { lines, has_more }) = client.logs_page(name, Some(limit), before).await else {
        model.message = Some(format!("logs {name}: fetch failed"));
        return;
    };
    let pane = model.logs.entry(name.to_string()).or_default();
    if pane.lines.is_empty() {
        pane.lines = lines.into_iter().map(|r| (r.at, r.line)).collect();
        pane.has_more = has_more;
        pane.follow = true;
        pane.scroll = 0;
        pane.loaded = true;
    } else {
        let anchor = pane.scroll;
        let mut merged: Vec<(u64, String)> = lines.into_iter().map(|r| (r.at, r.line)).collect();
        let added = merged.len();
        merged.append(&mut pane.lines);
        pane.lines = merged;
        pane.has_more = has_more;
        pane.scroll = anchor + added;
        pane.loaded = true;
    }
}

/// Prepend one older page, keeping the viewport anchored on the lines the
/// user was looking at.
async fn load_older(
    model: &mut TuiModel,
    client: &mut Client,
    name: &str,
    limit: u64,
    before: u64,
) {
    load_pane(model, client, name, limit as usize, Some(before)).await;
}
