use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use editor::Editor;
use futures::{TryStreamExt, pin_mut};
use gpui::{
    Action, App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, ParentElement, Pixels, Render, SharedString,
    StatefulInteractiveElement, Styled, Task, WeakEntity, Window, actions, div, px,
};
use gpui_tokio::Tokio;
use tokio_postgres::{Config, NoTls, SimpleQueryMessage, config::SslMode};
use ui::{Button, Clickable, Color, Disableable, IconName, Label, LabelCommon, StyledTypography};
use workspace::{
    Panel, Workspace,
    dock::{DockPosition, PanelEvent},
};

actions!(postgres_panel, [ToggleFocus]);

const MAX_ROWS: usize = 200;
const MAX_OUTPUT: usize = 64 * 1024;
const DATABASES: &str = "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate AND has_database_privilege(datname, 'CONNECT') ORDER BY datname";
const TABLES: &str = "SELECT table_schema, table_name FROM information_schema.tables WHERE table_type = 'BASE TABLE' AND table_schema NOT IN ('pg_catalog', 'information_schema') ORDER BY table_schema, table_name";

enum Request {
    Databases,
    Tables,
    Query(String),
}

async fn execute(
    mut config: Config,
    database: Option<String>,
    request: Request,
) -> Result<Vec<String>> {
    if let Some(database) = database {
        config.dbname(&database);
    }
    let (client, connection) = config.connect(NoTls).await?;
    let query = async {
        match request {
            Request::Databases => Ok(client
                .query(DATABASES, &[])
                .await?
                .into_iter()
                .map(|row| row.get(0))
                .collect()),
            Request::Tables => Ok(client
                .query(TABLES, &[])
                .await?
                .into_iter()
                .map(|row| format!("{}.{}", row.get::<_, String>(0), row.get::<_, String>(1)))
                .collect()),
            Request::Query(sql) => {
                let stream = client.simple_query_raw(&sql).await?;
                pin_mut!(stream);
                let mut lines = Vec::new();
                let mut rows = 0;
                let mut bytes = 0;
                let mut truncated = false;
                while let Some(message) = stream.try_next().await? {
                    if truncated {
                        continue;
                    }
                    let line = match message {
                        SimpleQueryMessage::RowDescription(columns) => columns
                            .iter()
                            .map(|column| column.name())
                            .collect::<Vec<_>>()
                            .join("  |  "),
                        SimpleQueryMessage::Row(row) => {
                            rows += 1;
                            if rows > MAX_ROWS {
                                truncated = true;
                                continue;
                            }
                            (0..row.len())
                                .map(|index| {
                                    row.get(index)
                                        .map(|value| value.replace(['\r', '\n'], " "))
                                        .unwrap_or_else(|| "NULL".into())
                                })
                                .collect::<Vec<_>>()
                                .join("  |  ")
                        }
                        SimpleQueryMessage::CommandComplete(count) => format!("{count} rows"),
                        _ => continue,
                    };
                    bytes += line.len() + 1;
                    if bytes > MAX_OUTPUT {
                        truncated = true;
                    } else {
                        lines.push(line);
                    }
                }
                if truncated {
                    lines.push("Preview truncated".into());
                }
                Ok(lines)
            }
        }
    };
    tokio::select! {
        result = query => result,
        result = connection => {
            result?;
            bail!("PostgreSQL connection closed")
        }
    }
}

pub(crate) struct PostgresPanel {
    workspace: WeakEntity<Workspace>,
    focus: FocusHandle,
    position: DockPosition,
    url: Entity<Editor>,
    password: Entity<Editor>,
    config: Option<Config>,
    databases: Vec<String>,
    database: Option<String>,
    tables: Vec<String>,
    result: Vec<String>,
    error: Option<String>,
    task: Option<Task<()>>,
}

impl PostgresPanel {
    pub(crate) fn new(
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let url = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("postgresql://user@localhost:5432/postgres", window, cx);
            editor
        });
        let password = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Password", window, cx);
            editor.set_masked(true, cx);
            editor
        });
        Self {
            workspace,
            focus: cx.focus_handle(),
            position: DockPosition::Right,
            url,
            password,
            config: None,
            databases: Vec::new(),
            database: None,
            tables: Vec::new(),
            result: Vec::new(),
            error: None,
            task: None,
        }
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(mut config) = self.url.read(cx).text(cx).trim().parse::<Config>() else {
            self.error = Some("Enter a valid PostgreSQL connection URL.".into());
            cx.notify();
            return;
        };
        if config.get_password().is_some() {
            self.error = Some("Enter the password in the masked field.".into());
            cx.notify();
            return;
        }
        let password = self.password.read(cx).text(cx);
        if !password.is_empty() {
            config.password(password);
        }
        if config.get_ssl_mode() == SslMode::Require {
            self.error =
                Some("This panel supports local PostgreSQL connections without TLS.".into());
            cx.notify();
            return;
        }
        if config.get_hosts().iter().any(|host| match host {
            tokio_postgres::config::Host::Tcp(host) => {
                !matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1")
            }
            #[cfg(unix)]
            tokio_postgres::config::Host::Unix(_) => false,
        }) || config
            .get_hostaddrs()
            .iter()
            .any(|address| !address.is_loopback())
        {
            self.error = Some("Use a local PostgreSQL address.".into());
            cx.notify();
            return;
        }
        config.ssl_mode(SslMode::Disable);
        self.password
            .update(cx, |editor, cx| editor.set_text("", window, cx));
        self.config = None;
        self.databases.clear();
        self.database = None;
        self.tables.clear();
        self.result.clear();
        self.submit(
            config.clone(),
            None,
            Request::Databases,
            cx,
            move |panel, databases| {
                panel.config = Some(config);
                panel.databases = databases;
            },
        );
    }

    fn select_database(&mut self, database: String, cx: &mut Context<Self>) {
        let Some(config) = self.config.clone() else {
            return;
        };
        self.database = Some(database.clone());
        self.tables.clear();
        self.result.clear();
        self.submit(
            config,
            Some(database),
            Request::Tables,
            cx,
            |panel, tables| {
                panel.tables = tables;
            },
        );
    }

    fn run_sql(&mut self, cx: &mut Context<Self>) {
        let (Some(config), Some(database)) = (self.config.clone(), self.database.clone()) else {
            return;
        };
        let sql = self
            .workspace
            .read_with(cx, |workspace, cx| {
                let editor = workspace.active_item_as::<Editor>(cx)?;
                let editor = editor.read(cx);
                let buffer = editor.buffer().read(cx).as_singleton()?;
                let file = buffer.read(cx).file()?;
                file.file_name(cx)
                    .to_ascii_lowercase()
                    .ends_with(".sql")
                    .then(|| editor.text(cx))
            })
            .ok()
            .flatten();
        let Some(sql) = sql.filter(|sql| !sql.trim().is_empty()) else {
            self.error = Some("Open a nonempty .sql file in the active editor.".into());
            cx.notify();
            return;
        };
        self.result.clear();
        self.submit(
            config,
            Some(database),
            Request::Query(sql),
            cx,
            |panel, result| {
                panel.result = result;
            },
        );
    }

    fn submit(
        &mut self,
        config: Config,
        database: Option<String>,
        request: Request,
        cx: &mut Context<Self>,
        apply: impl FnOnce(&mut Self, Vec<String>) + 'static,
    ) {
        self.error = None;
        let task = Tokio::spawn_result(cx, async move {
            tokio::time::timeout(Duration::from_secs(30), execute(config, database, request))
                .await
                .map_err(|_| anyhow!("PostgreSQL operation timed out"))?
        });
        self.task = Some(cx.spawn(async move |panel, cx| {
            let result = task.await;
            panel
                .update(cx, |panel, cx| {
                    panel.task = None;
                    match result {
                        Ok(data) => apply(panel, data),
                        Err(error) => {
                            panel.error = Some(
                                error
                                    .downcast_ref::<tokio_postgres::Error>()
                                    .and_then(|error| error.as_db_error())
                                    .map_or_else(
                                        || format!("{error:#}"),
                                        |error| error.message().to_owned(),
                                    ),
                            )
                        }
                    }
                    cx.notify();
                })
                .ok();
        }));
        cx.notify();
    }
}

impl Focusable for PostgresPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<PanelEvent> for PostgresPanel {}

impl Render for PostgresPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.task.is_some();
        div()
            .id("postgres-panel")
            .size_full()
            .track_focus(&self.focus)
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(Label::new("PostgreSQL"))
            .child(div().border_1().p_1().child(self.url.clone()))
            .child(div().border_1().p_1().child(self.password.clone()))
            .child(
                Button::new("connect", "Connect")
                    .disabled(busy)
                    .on_click(cx.listener(|panel, _, window, cx| panel.connect(window, cx))),
            )
            .children(
                self.error
                    .as_ref()
                    .map(|error| Label::new(error.clone()).color(Color::Error)),
            )
            .children(busy.then(|| Label::new("Working…").color(Color::Muted)))
            .children(self.config.is_some().then(|| Label::new("Databases")))
            .children(self.databases.iter().map(|database| {
                let database = database.clone();
                Button::new(SharedString::from(database.clone()), database.clone())
                    .disabled(busy || self.database.as_ref() == Some(&database))
                    .on_click(cx.listener(move |panel, _, _, cx| {
                        panel.select_database(database.clone(), cx)
                    }))
            }))
            .children(
                self.database
                    .as_ref()
                    .map(|database| Label::new(format!("{database} tables"))),
            )
            .children(self.tables.iter().map(|table| Label::new(table.clone())))
            .child(
                Button::new("run-sql", "Run SQL File")
                    .disabled(busy || self.database.is_none())
                    .on_click(cx.listener(|panel, _, _, cx| panel.run_sql(cx))),
            )
            .children(self.result.iter().map(|line| {
                div()
                    .font_buffer(cx)
                    .text_xs()
                    .child(SharedString::from(line.clone()))
            }))
    }
}

impl Panel for PostgresPanel {
    fn persistent_name() -> &'static str {
        "PostgreSQL Panel"
    }
    fn panel_key() -> &'static str {
        "postgres_panel"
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
        px(360.)
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Server)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("PostgreSQL Panel")
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }
    fn activation_priority(&self) -> u32 {
        9
    }
}
