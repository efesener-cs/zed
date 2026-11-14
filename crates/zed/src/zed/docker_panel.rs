use std::{collections::VecDeque, process::Stdio, time::Duration};

use anyhow::{Context as _, Result, bail};
use gpui::{
    Action, App, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    ParentElement, Pixels, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    Task, Window, actions, div, px,
};
use serde::Deserialize;
use smol::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::Command,
};
use theme::ActiveTheme;
use ui::{
    Button, Clickable, Color, ContextMenu, ContextMenuEntry, Disableable, IconName, Label,
    LabelCommon, StyledTypography, right_click_menu,
};
use workspace::Panel;
use workspace::dock::{DockPosition, PanelEvent};

const REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const LOG_HISTORY: usize = 500;
const LOG_LINE_BYTES: usize = 4096;

actions!(
    docker_panel,
    [
        /// Opens or focuses the Docker panel.
        ToggleFocus
    ]
);

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Container {
    #[serde(rename = "ID")]
    id: String,
    names: String,
    state: String,
    status: String,
}

#[derive(Clone, Copy)]
enum LifecycleAction {
    Start,
    Stop,
    Restart,
}

impl LifecycleAction {
    const ALL: [Self; 3] = [Self::Start, Self::Stop, Self::Restart];

    fn command(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Start => "Start",
            Self::Stop => "Stop",
            Self::Restart => "Restart",
        }
    }

    fn enabled(self, state: &str) -> bool {
        match self {
            Self::Start => matches!(state, "created" | "exited"),
            Self::Stop => matches!(state, "running" | "restarting"),
            Self::Restart => matches!(state, "running" | "restarting" | "exited"),
        }
    }
}

struct ContainerList {
    context: String,
    containers: Vec<Container>,
}

struct ContainerLogs {
    id: String,
    name: String,
    lines: VecDeque<SharedString>,
    status: SharedString,
    scroll: ScrollHandle,
}

pub(crate) struct DockerPanel {
    focus_handle: FocusHandle,
    position: DockPosition,
    list: Option<ContainerList>,
    list_error: Option<SharedString>,
    logs: Option<ContainerLogs>,
    refresh_task: Option<Task<()>>,
    log_task: Option<Task<()>>,
    lifecycle_task: Option<Task<()>>,
    lifecycle_error: Option<SharedString>,
}

async fn docker_output(arguments: &[&str]) -> Result<String> {
    let output = Command::new("docker")
        .args(arguments)
        .kill_on_drop(true)
        .output()
        .await
        .context("Could not run Docker CLI")?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8(output.stdout)?)
}

async fn list_containers() -> Result<ContainerList> {
    let context = docker_output(&["context", "show"]).await?;
    let output = docker_output(&["ps", "--all", "--no-trunc", "--format", "{{json .}}"]).await?;
    let containers = output
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()
        .context("Could not read Docker container list")?;
    Ok(ContainerList {
        context: context.trim().to_owned(),
        containers,
    })
}

async fn read_log_lines(
    reader: impl AsyncRead + Unpin,
    mut append: impl FnMut(SharedString) -> Result<()>,
) -> Result<()> {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut truncated = false;
    // Consume oversized lines without growing the buffer or splitting them into fake log entries.
    loop {
        let bytes = reader.fill_buf().await?;
        if bytes.is_empty() {
            if !line.is_empty() {
                append(format_log_line(&line, truncated))?;
            }
            return Ok(());
        }

        let newline = bytes.iter().position(|byte| *byte == b'\n');
        let content_length = newline.unwrap_or(bytes.len());
        let copy_length = content_length.min(LOG_LINE_BYTES - line.len());
        line.extend_from_slice(&bytes[..copy_length]);
        truncated |= copy_length < content_length;
        reader.consume(content_length + usize::from(newline.is_some()));
        if newline.is_some() {
            append(format_log_line(&line, truncated))?;
            line.clear();
            truncated = false;
        }
    }
}

fn format_log_line(line: &[u8], truncated: bool) -> SharedString {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let text = String::from_utf8_lossy(line);
    if truncated {
        format!("{text}…").into()
    } else {
        text.into_owned().into()
    }
}

impl DockerPanel {
    pub(crate) fn new(cx: &App) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            position: DockPosition::Left,
            list: None,
            list_error: None,
            logs: None,
            refresh_task: None,
            log_task: None,
            lifecycle_task: None,
            lifecycle_error: None,
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.list_error = None;
        self.refresh_task = Some(cx.spawn(async move |panel, cx| {
            loop {
                let timeout = cx.background_executor().timer(LIST_TIMEOUT);
                let result = smol::future::race(list_containers(), async {
                    timeout.await;
                    bail!("Docker did not respond within 10 seconds")
                })
                .await;
                if panel
                    .update(cx, |panel, cx| {
                        match result {
                            Ok(list) => {
                                if panel
                                    .list
                                    .as_ref()
                                    .is_some_and(|previous| previous.context != list.context)
                                    || panel.logs.as_ref().is_some_and(|logs| {
                                        !list
                                            .containers
                                            .iter()
                                            .any(|container| container.id == logs.id)
                                    })
                                {
                                    panel.log_task = None;
                                    panel.logs = None;
                                }
                                panel.list = Some(list);
                                panel.list_error = None;
                            }
                            Err(error) => panel.list_error = Some(format!("{error:#}").into()),
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(REFRESH_INTERVAL).await;
            }
        }));
        cx.notify();
    }

    fn select_container(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(container) = self
            .list
            .as_ref()
            .and_then(|list| list.containers.iter().find(|container| container.id == id))
        else {
            return;
        };
        let id = container.id.clone();
        self.logs = Some(ContainerLogs {
            id: id.clone(),
            name: container.names.clone(),
            lines: VecDeque::with_capacity(LOG_HISTORY),
            status: "Following logs".into(),
            scroll: ScrollHandle::new(),
        });
        self.log_task = Some(cx.spawn(async move |panel, cx| {
            let read_logs = async || -> Result<()> {
                let mut child = Command::new("docker")
                    .args(["logs", "--follow", "--tail", "200", &id])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
                    .context("Could not run Docker CLI")?;
                let stdout = child.stdout.take().context("Missing Docker stdout")?;
                let stderr = child.stderr.take().context("Missing Docker stderr")?;
                let mut stdout_cx = cx.clone();
                let mut stderr_cx = cx.clone();
                futures::try_join!(
                    read_log_lines(stdout, |line| panel.update(&mut stdout_cx, |panel, cx| {
                        panel.append_log(line, cx);
                    })),
                    read_log_lines(stderr, |line| panel.update(&mut stderr_cx, |panel, cx| {
                        panel.append_log(line, cx);
                    })),
                )?;
                let status = child.status().await?;
                if !status.success() {
                    bail!("Docker logs exited with {status}");
                }
                Ok(())
            };
            let result = read_logs().await;
            panel
                .update(cx, |panel, cx| {
                    if let Some(logs) = &mut panel.logs {
                        logs.status = match result {
                            Ok(()) => "Log stream ended".into(),
                            Err(error) => format!("{error:#}").into(),
                        };
                    }
                    cx.notify();
                })
                .ok();
        }));
        cx.notify();
    }

    fn run_lifecycle(&mut self, id: &str, action: LifecycleAction, cx: &mut Context<Self>) {
        if self.lifecycle_task.is_some() || self.list_error.is_some() {
            return;
        }
        let Some(list) = &self.list else {
            return;
        };
        let Some(container) = list.containers.iter().find(|container| container.id == id) else {
            return;
        };
        if !action.enabled(&container.state) {
            return;
        }
        let id = container.id.clone();
        let context = list.context.clone();
        self.lifecycle_error = None;
        self.lifecycle_task = Some(cx.spawn(async move |panel, cx| {
            let result = async {
                let current = docker_output(&["context", "show"]).await?;
                if current.trim() != context {
                    bail!("Docker context changed. Select the container again.");
                }
                docker_output(&[action.command(), &id]).await?;
                Ok(())
            };
            let timeout = cx.background_executor().timer(Duration::from_secs(60));
            let result = smol::future::race(result, async {
                timeout.await;
                bail!("Docker operation timed out")
            })
            .await;
            panel
                .update(cx, |panel, cx| {
                    if let Err(error) = result {
                        panel.lifecycle_error =
                            Some(format!("{}: {error:#}", action.label()).into());
                    } else if !matches!(action, LifecycleAction::Stop)
                        && panel.logs.as_ref().is_some_and(|logs| logs.id == id)
                    {
                        panel.select_container(&id, cx);
                    }
                    panel.lifecycle_task = None;
                    if panel.refresh_task.is_some() {
                        panel.refresh(cx);
                    }
                    cx.notify();
                })
                .ok();
        }));
        cx.notify();
    }

    fn append_log(&mut self, line: SharedString, cx: &mut Context<Self>) {
        if let Some(logs) = &mut self.logs {
            let at_bottom = logs.scroll.max_offset().y + logs.scroll.offset().y <= px(2.);
            if logs.lines.len() == LOG_HISTORY {
                logs.lines.pop_front();
            }
            logs.lines.push_back(line);
            if at_bottom {
                logs.scroll.scroll_to_bottom();
            }
            cx.notify();
        }
    }
}

impl Focusable for DockerPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for DockerPanel {}

impl Render for DockerPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let selected_id = self.logs.as_ref().map(|logs| logs.id.as_str());
        let mut containers = div()
            .id("docker-containers")
            .min_h(px(0.))
            .max_h(px(220.))
            .overflow_y_scroll();
        if let Some(list) = &self.list {
            if list.containers.is_empty() && self.list_error.is_none() {
                containers = containers.child(Label::new("No containers").color(Color::Muted));
            }
            for container in &list.containers {
                let id = container.id.clone();
                let selected = selected_id == Some(id.as_str());
                let menu_id = id.clone();
                let menu_context = list.context.clone();
                let panel = cx.weak_entity();
                let row = div()
                    .id(SharedString::from(id.clone()))
                    .flex()
                    .flex_col()
                    .px_2()
                    .py_1()
                    .cursor_pointer()
                    .rounded_sm()
                    .bg(if selected {
                        colors.element_selected
                    } else {
                        colors.element_background
                    })
                    .hover(|style| style.bg(colors.element_hover))
                    .on_click(cx.listener(move |panel, _, _, cx| panel.select_container(&id, cx)))
                    .child(Label::new(container.names.clone()))
                    .child(Label::new(container.status.clone()).color(Color::Muted));
                containers = containers.child(
                    right_click_menu(SharedString::from(container.id.clone()))
                        .trigger(|_, _, _| row)
                        .maybe_menu(move |window, cx| {
                            let entity = panel.upgrade()?;
                            let view = entity.read(cx);
                            let list = view.list.as_ref()?;
                            if list.context != menu_context {
                                return None;
                            }
                            let container =
                                list.containers.iter().find(|item| item.id == menu_id)?;
                            let state = container.state.clone();
                            let busy = view.lifecycle_task.is_some() || view.list_error.is_some();
                            Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                                for action in LifecycleAction::ALL {
                                    let panel = panel.clone();
                                    let id = menu_id.clone();
                                    let context = menu_context.clone();
                                    menu = menu.item(
                                        ContextMenuEntry::new(action.label())
                                            .disabled(busy || !action.enabled(&state))
                                            .handler(move |_, cx| {
                                                panel
                                                    .update(cx, |panel, cx| {
                                                        if panel.list.as_ref().is_some_and(|list| {
                                                            list.context == context
                                                        }) {
                                                            panel.run_lifecycle(&id, action, cx);
                                                        }
                                                    })
                                                    .ok();
                                            }),
                                    );
                                }
                                let panel = panel.clone();
                                let id = menu_id.clone();
                                let context = menu_context.clone();
                                menu.separator().entry("View Logs", None, move |_, cx| {
                                    panel
                                        .update(cx, |panel, cx| {
                                            if panel
                                                .list
                                                .as_ref()
                                                .is_some_and(|list| list.context == context)
                                            {
                                                panel.select_container(&id, cx);
                                            }
                                        })
                                        .ok();
                                })
                            }))
                        }),
                );
            }
        } else if self.list_error.is_none() {
            containers = containers.child(Label::new("Loading containers…").color(Color::Muted));
        }

        let mut panel = div()
            .size_full()
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(Label::new("Docker"));
        if let Some(list) = &self.list {
            panel = panel.child(Label::new(list.context.clone()).color(Color::Muted));
        }
        if let Some(error) = &self.list_error {
            panel = panel.child(
                div()
                    .text_color(cx.theme().status().error)
                    .child(error.clone()),
            );
        }
        panel = panel.child(containers);
        if let Some(error) = &self.lifecycle_error {
            panel = panel.child(
                div()
                    .text_color(cx.theme().status().error)
                    .child(error.clone()),
            );
        }
        if let Some(logs) = &self.logs {
            let state = self
                .list
                .as_ref()
                .and_then(|list| {
                    list.containers
                        .iter()
                        .find(|container| container.id == logs.id)
                })
                .map(|container| container.state.as_str());
            panel = panel
                .child(
                    div()
                        .border_t_1()
                        .border_color(colors.border)
                        .pt_2()
                        .child(Label::new(logs.name.clone())),
                )
                .child(div().flex().flex_wrap().gap_1().children(
                    LifecycleAction::ALL.into_iter().map(|action| {
                        let id = logs.id.clone();
                        Button::new(action.command(), action.label())
                            .disabled(
                                self.lifecycle_task.is_some()
                                    || self.list_error.is_some()
                                    || !state.is_some_and(|state| action.enabled(state)),
                            )
                            .on_click(cx.listener(move |panel, _, _, cx| {
                                panel.run_lifecycle(&id, action, cx);
                            }))
                    }),
                ))
                .child(Label::new(logs.status.clone()).color(Color::Muted))
                .child(
                    div()
                        .id("docker-logs")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_scroll()
                        .track_scroll(&logs.scroll)
                        .font_buffer(cx)
                        .text_xs()
                        .children(logs.lines.iter().map(|line| {
                            div().whitespace_nowrap().min_h(px(16.)).child(line.clone())
                        })),
                );
        }
        panel
    }
}
impl Panel for DockerPanel {
    fn persistent_name() -> &'static str {
        "Docker Panel"
    }

    fn panel_key() -> &'static str {
        "docker_panel"
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        self.position
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        self.position = position;
        cx.notify();
    }

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(280.)
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Server)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Docker Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        if active {
            self.refresh(cx);
        } else {
            self.refresh_task = None;
            self.log_task = None;
            self.logs = None;
        }
    }

    fn activation_priority(&self) -> u32 {
        8
    }
}
