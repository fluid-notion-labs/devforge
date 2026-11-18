//! devforge-gpui (M4): GPUI front-end over the same IPC contract as the TUI —
//! `Verb` in, `StreamEvent` out; the engine owns all state (plan/spec.md
//! "Front-ends"). The canvas here is the subset the spec calls the daily
//! driver: profile buttons + service cards with live state; the timeline and
//! multi-pane log compare stay future work.

use std::path::{Path, PathBuf};

use devforge_core::client::{Client, ScenarioStatus};
use devforge_core::ipc::{StreamEvent, Verb};
use devforge_core::state::ServiceState;
use gpui::prelude::*;
use gpui::{
    App, Bounds, ClickEvent, Context, IntoElement, ParentElement, Point, Render, SharedString,
    Styled, Window, WindowBounds, WindowOptions, div, px, rgb,
};
use gpui_platform::application;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

/// Palette: dark surfaces matching the TUI's visual language.
const BG: u32 = 0x10_10_14;
const PANEL: u32 = 0x16_16_1b;
const TEXT: u32 = 0xd8_d8_df;
const TEXT_DIM: u32 = 0x9a_9a_a5;
const BUTTON_BG: u32 = 0x26_26_2e;
const BUTTON_HOVER: u32 = 0x32_32_3c;

/// State-chip color per the spec's service dot mapping.
fn state_color(state: ServiceState) -> u32 {
    match state {
        ServiceState::Idle => TEXT_DIM,
        ServiceState::Starting | ServiceState::Compiling => 0xd9_a2_4a,
        ServiceState::Up => 0x3f_bf_6f,
        ServiceState::Failed => 0xb0_5a_5a,
        ServiceState::Stopping => 0x6a_6a_75,
    }
}

/// One service card's data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceRow {
    pub name: String,
    pub state: ServiceState,
    pub lazy: bool,
    pub port: Option<u16>,
}

/// The window model: a scenario snapshot plus live stream deltas.
#[derive(Debug, Default)]
pub struct Model {
    pub scenario: SharedString,
    pub services: Vec<ServiceRow>,
    pub profiles: Vec<String>,
    pub message: Option<SharedString>,
}

impl Model {
    /// Replace everything from a `scenario_status` snapshot.
    pub fn apply_status(&mut self, status: &ScenarioStatus) {
        self.scenario = status.name.clone().into();
        self.profiles = status.profiles.clone();
        self.services = status
            .services
            .iter()
            .map(|s| ServiceRow {
                name: s.name.clone(),
                state: s.state,
                lazy: s.lazy,
                port: s.port,
            })
            .collect();
    }

    /// Apply one stream event (transitions move a card's state).
    pub fn apply_event(&mut self, event: &StreamEvent) {
        if let StreamEvent::Transition(t) = event
            && let Some(row) = self.services.iter_mut().find(|s| s.name == t.service)
        {
            row.state = t.to;
        }
    }
}

/// Commands the window sends; the IPC task translates to `Verb`s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    StartProfile(String),
    StartService(String),
    StopService(String),
    StopAll,
    Reload,
}

/// Events the IPC task pushes to the window.
#[derive(Debug)]
enum UiEvent {
    Status(ScenarioStatus),
    Stream(StreamEvent),
    Message(String),
}

/// The devforge window: profile buttons, service cards, a status line.
pub struct DevforgeApp {
    model: Model,
    cmd_tx: UnboundedSender<Cmd>,
}

impl DevforgeApp {
    fn new(cmd_tx: UnboundedSender<Cmd>) -> Self {
        Self {
            model: Model::default(),
            cmd_tx,
        }
    }

    fn send(&self, cmd: Cmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    fn apply(&mut self, event: UiEvent) {
        match event {
            UiEvent::Status(status) => self.model.apply_status(&status),
            UiEvent::Stream(event) => self.model.apply_event(&event),
            UiEvent::Message(text) => self.model.message = Some(text.into()),
        }
    }

    fn button(
        &self,
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        cmd: Cmd,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let label = label.into();
        div()
            .id(id.into())
            .px_2()
            .py_1()
            .rounded_sm()
            .bg(rgb(BUTTON_BG))
            .text_size(px(11.0))
            .text_color(rgb(TEXT))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(BUTTON_HOVER)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, _cx| {
                this.send(cmd.clone());
            }))
            .child(label)
    }
}

impl Render for DevforgeApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .text_size(px(12.0))
            // header
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(div().text_xs().text_color(rgb(TEXT_DIM)).child("DEVFORGE"))
                    .child(div().child(self.model.scenario.clone())),
            )
            // profile buttons + stop
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .children(self.model.profiles.iter().map(|p| {
                        self.button(format!("profile-{p}"), p, Cmd::StartProfile(p.clone()), cx)
                    }))
                    .child(self.button("stop-all", "stop", Cmd::StopAll, cx))
                    .child(self.button("reload", "reload", Cmd::Reload, cx)),
            )
            // service cards
            .children(
                self.model
                    .services
                    .iter()
                    .map(|row| {
                        let port = row.port.map(|p| format!(":{p}")).unwrap_or_default();
                        let lazy = if row.lazy { " lazy" } else { "" };
                        div()
                            .id(SharedString::from(format!("service-{}", row.name)))
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(PANEL))
                            .child(
                                div()
                                    .w(px(8.0))
                                    .h(px(8.0))
                                    .rounded_full()
                                    .bg(rgb(state_color(row.state))),
                            )
                            .child(div().child(row.name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(state_color(row.state)))
                                    .child(format!("{:?}{}{}", row.state, lazy, port)),
                            )
                    })
                    .collect::<Vec<_>>(),
            )
            // status line
            .when_some(self.model.message.clone(), |el, msg| {
                el.child(div().pt_2().text_xs().text_color(rgb(TEXT_DIM)).child(msg))
            })
    }
}

/// Run the devforge GPUI app against the daemon socket at `socket`.
///
/// # Errors
///
/// Panics surface as process exit from gpui; transport errors are reported
/// in-window through the message line instead.
pub fn run(socket: &Path) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let socket = socket.to_path_buf();

    application().run(move |cx: &mut App| {
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiEvent>();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();
        rt.spawn(ipc(socket, ui_tx, cmd_rx));

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: gpui::size(px(420.0), px(420.0)),
                })),
                ..Default::default()
            },
            |_, cx| {
                let app = cx.new(|_| DevforgeApp::new(cmd_tx));
                let pump = app.clone();
                cx.spawn(async move |cx| {
                    while let Some(event) = ui_rx.recv().await {
                        pump.update(cx, |app, cx| {
                            app.apply(event);
                            cx.notify();
                        });
                    }
                })
                .detach();
                app
            },
        )
        .expect("devforge-gpui: failed to open window");
        cx.activate(true);
    });
    Ok(())
}

/// The IPC task: one control connection for verbs, one subscription
/// connection for stream events, both pushed to the window. Same shape as
/// the TUI's `run` — including the spawn-detached-daemon handshake.
async fn ipc(socket: PathBuf, ui_tx: UnboundedSender<UiEvent>, mut cmd_rx: UnboundedReceiver<Cmd>) {
    if let Err(e) = Client::connect(&socket).await
        && let Err(why) = devforge_core::ipc::spawn_detached_daemon(Path::new("."))
    {
        let _ = ui_tx.send(UiEvent::Message(format!(
            "no daemon on {} ({e}); spawn failed: {why}",
            socket.display()
        )));
        return;
    }
    let mut client = match connect_poll(&socket).await {
        Some(client) => client,
        None => {
            let _ = ui_tx.send(UiEvent::Message(format!(
                "spawned the daemon, but {} is still not answering (see .devforge/daemon.log)",
                socket.display()
            )));
            return;
        }
    };

    // Stream events arrive on their own connection.
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<StreamEvent>();
    let sub_socket = socket.clone();
    tokio::spawn(async move {
        let _ = Client::subscribe(sub_socket, ev_tx).await;
    });

    if let Ok(status) = client.status().await {
        let _ = ui_tx.send(UiEvent::Status(status));
    }

    loop {
        tokio::select! {
            event = ev_rx.recv() => match event {
                None => {
                    let _ = ui_tx.send(UiEvent::Message("daemon stream closed".into()));
                    return;
                }
                Some(event) => {
                    let _ = ui_tx.send(UiEvent::Stream(event));
                }
            },
            cmd = cmd_rx.recv() => match cmd {
                None => return,
                Some(cmd) => {
                    let verb = match cmd {
                        Cmd::StartProfile(p) => Verb::ScenarioStart { profile: Some(p) },
                        Cmd::StartService(name) => Verb::ServiceStart { name, wait_for_ready: None },
                        Cmd::StopService(name) => Verb::ServiceStop { name },
                        Cmd::StopAll => Verb::ScenarioStop,
                        Cmd::Reload => Verb::ScenarioReload,
                    };
                    let _ = client.call(&verb).await;
                    // Resync: a full snapshot keeps the cards honest even
                    // when the reply payload changes shape.
                    if let Ok(status) = client.status().await {
                        let _ = ui_tx.send(UiEvent::Status(status));
                    }
                }
            },
        }
    }
}

/// Poll by connecting: a stale socket file exists but refuses connections.
async fn connect_poll(socket: &Path) -> Option<Client> {
    for _ in 0..50 {
        if let Ok(client) = Client::connect(socket).await {
            return Some(client);
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> ScenarioStatus {
        serde_json::from_value(serde_json::json!({
            "name": "pview",
            "profile": null,
            "profiles": ["all", "scratch"],
            "services": [
                { "name": "web", "state": "up", "port": 5173 },
                { "name": "search", "state": "idle", "lazy": true }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn status_snapshot_fills_cards() {
        let mut model = Model::default();
        model.apply_status(&status());
        assert_eq!(model.scenario.as_ref(), "pview");
        assert_eq!(model.profiles, vec!["all", "scratch"]);
        assert_eq!(model.services.len(), 2);
        assert_eq!(model.services[0].state, ServiceState::Up);
        assert_eq!(model.services[0].port, Some(5173));
        assert!(model.services[1].lazy);
    }

    #[test]
    fn transitions_move_the_matching_card() {
        let mut model = Model::default();
        model.apply_status(&status());
        let event: StreamEvent = serde_json::from_value(serde_json::json!({
            "kind": "transition",
            "data": { "service": "web", "from": "up", "to": "compiling", "cause": "provider_pattern", "pattern": "vite hmr", "at_unix_ms": 1 }
        }))
        .unwrap();
        model.apply_event(&event);
        assert_eq!(model.services[0].state, ServiceState::Compiling);
        assert_eq!(model.services[1].state, ServiceState::Idle);
    }
}
