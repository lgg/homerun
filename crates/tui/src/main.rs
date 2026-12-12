use std::io;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use crossterm::{
    cursor::Show,
    event::KeyEventKind,
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use homerun::app::{Action, App};
use homerun::client::DaemonClient;
use homerun::event::{start_event_loop, start_ws_forwarding, AppEvent};
use homerun::ui;

struct TerminalRestoreGuard;

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen, Show);
    }
}

#[derive(Parser)]
#[command(
    name = "homerun",
    about = "HomeRun — GitHub Actions self-hosted runner manager",
    version
)]
struct Cli {
    /// Disable TUI, use plain CLI output
    #[arg(long)]
    no_tui: bool,

    /// Subcommand for CLI mode
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(clap::Subcommand)]
enum Commands {
    /// List all runners
    List,
    /// Show runner and system status
    Status {
        /// Include the full runner table
        #[arg(long)]
        verbose: bool,
    },
    /// Show version, author, and project information
    About,
    /// Authenticate through GitHub Device Flow or a personal access token
    Login {
        /// Authenticate directly with a GitHub token instead of Device Flow
        #[arg(long)]
        token: Option<String>,
    },
    /// Remove the stored GitHub authentication
    Logout,
    /// Create one or more runners
    Add {
        /// Runner name, or name prefix when --count is greater than one
        name: String,
        /// Repository in owner/name form
        #[arg(long)]
        repo: String,
        /// Number of runners to create
        #[arg(long, default_value_t = 1)]
        count: u8,
        /// Comma-separated runner labels
        #[arg(long, value_delimiter = ',')]
        labels: Option<Vec<String>>,
        /// Runner mode: app or service; create container runners in the desktop app
        #[arg(long)]
        mode: Option<String>,
    },
    /// Start a runner by ID, technical name, or display name
    Start { runner: String },
    /// Stop a runner by ID, technical name, or display name
    Stop { runner: String },
    /// Restart a runner by ID, technical name, or display name
    Restart { runner: String },
    /// Delete a runner by ID, technical name, or display name
    Remove { runner: String },
    /// Change a stopped runner's mode
    SetMode { runner: String, mode: String },
    /// Scan for repos that use self-hosted runners
    Scan {
        path: Option<String>,
        #[arg(long)]
        remote: bool,
    },
    /// Manage the HomeRun daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
}

#[derive(clap::Subcommand)]
enum DaemonAction {
    Start,
    Stop,
    Restart,
    /// Manage launch-at-login registration
    Autostart {
        #[command(subcommand)]
        action: AutostartAction,
    },
}

#[derive(clap::Subcommand)]
enum AutostartAction {
    Enable,
    Disable,
    Status,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.no_tui || cli.command.is_some() {
        return homerun::cli::run(cli.command.map(|c| match c {
            Commands::List => homerun::cli::CliCommand::List,
            Commands::Status { verbose } => homerun::cli::CliCommand::Status { verbose },
            Commands::About => homerun::cli::CliCommand::About,
            Commands::Login { token } => homerun::cli::CliCommand::Login { token },
            Commands::Logout => homerun::cli::CliCommand::Logout,
            Commands::Add {
                name,
                repo,
                count,
                labels,
                mode,
            } => homerun::cli::CliCommand::Add {
                name,
                repo,
                count,
                labels,
                mode,
            },
            Commands::Start { runner } => homerun::cli::CliCommand::Start { runner },
            Commands::Stop { runner } => homerun::cli::CliCommand::Stop { runner },
            Commands::Restart { runner } => homerun::cli::CliCommand::Restart { runner },
            Commands::Remove { runner } => homerun::cli::CliCommand::Remove { runner },
            Commands::SetMode { runner, mode } => {
                homerun::cli::CliCommand::SetMode { runner, mode }
            }
            Commands::Scan { path, remote } => homerun::cli::CliCommand::Scan { path, remote },
            Commands::Daemon { action } => homerun::cli::CliCommand::Daemon(match action {
                DaemonAction::Start => homerun::cli::DaemonAction::Start,
                DaemonAction::Stop => homerun::cli::DaemonAction::Stop,
                DaemonAction::Restart => homerun::cli::DaemonAction::Restart,
                DaemonAction::Autostart { action } => {
                    homerun::cli::DaemonAction::Autostart(match action {
                        AutostartAction::Enable => homerun::cli::AutostartAction::Enable,
                        AutostartAction::Disable => homerun::cli::AutostartAction::Disable,
                        AutostartAction::Status => homerun::cli::AutostartAction::Status,
                    })
                }
            }),
        }))
        .await;
    }

    run_tui().await
}

async fn run_tui() -> Result<()> {
    let client = DaemonClient::default_socket()?;
    let mut app = App::new();

    // Check daemon connectivity
    match bounded_poll(client.health()).await {
        Ok(_) => app.daemon_connected = true,
        Err(_) => {
            app.daemon_connected = false;
            app.active_tab = homerun::app::Tab::Daemon;
        }
    }

    // Initial data load
    if let Ok(runners) = bounded_poll(client.list_runners()).await {
        app.replace_runners(runners);
    }
    if let Ok(auth) = bounded_poll(client.auth_status()).await {
        app.auth_status = Some(auth);
    }
    if let Ok(metrics) = bounded_poll(client.get_metrics()).await {
        app.metrics = Some(metrics);
    }

    // Auto-start device flow if not authenticated
    let auto_login =
        app.auth_status.as_ref().is_some_and(|a| !a.authenticated) && app.daemon_connected;

    // Set up terminal
    enable_raw_mode()?;
    // Install rollback immediately: even failure to enter the alternate
    // screen must restore the terminal's input mode.
    let _terminal_restore = TerminalRestoreGuard;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Start event loop — get both sender and receiver
    let tick_rate = Duration::from_millis(2000);
    let (event_tx, mut events, refresh) = start_event_loop(tick_rate)?;

    start_ws_forwarding(event_tx.clone(), refresh.clone(), client.clone());

    if auto_login {
        if let Ok(flow) = bounded_poll(client.start_device_flow()).await {
            let device_code = flow.device_code.clone();
            let interval = flow.interval;
            app.login_state = Some(homerun::app::LoginState::Polling {
                device_code: flow.device_code,
                user_code: flow.user_code,
                verification_uri: flow.verification_uri,
                interval,
            });
            start_login_polling(event_tx.clone(), device_code, interval);
        }
    }

    // Main loop
    let mut last_metrics = std::time::Instant::now();
    let mut poll_task: Option<tokio::task::JoinHandle<PollSnapshot>> = None;
    let mut action_task: Option<tokio::task::JoinHandle<(Action, Result<ActionEffect>)>> = None;
    loop {
        terminal.draw(|f| ui::draw(f, &app))?;

        let event = tokio::select! {
            event = events.recv() => event,
            _ = refresh.notified(), if poll_task.is_none() => Some(AppEvent::Tick),
            result = async {
                match action_task.as_mut() {
                    Some(task) => task.await,
                    None => std::future::pending().await,
                }
            } => {
                action_task = None;
                if let Some(task) = poll_task.take() {
                    task.abort();
                }
                match result {
                    Ok((action, result)) => apply_action_result(&mut app, &action, result, event_tx.clone()),
                    Err(error) => app.status_message = Some(format!("Operation task failed: {error}")),
                }
                refresh.notify_one();
                continue;
            }
            result = async {
                match poll_task.as_mut() {
                    Some(task) => task.await,
                    None => std::future::pending().await,
                }
            } => {
                poll_task = None;
                match result {
                    Ok(snapshot) => snapshot.apply(&mut app),
                    Err(error) => app.status_message = Some(format!("Refresh task failed: {error}")),
                }
                continue;
            }
        };
        if let Some(event) = event {
            match event {
                AppEvent::Key(key) => {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    if let Some(action) = app.handle_key(key.code, key.modifiers) {
                        if action_task.is_some() {
                            app.status_message = Some("Another operation is in progress".into());
                        } else {
                            if let Some(task) = poll_task.take() {
                                task.abort();
                            }
                            let context = ActionContext::capture(&app, &action);
                            let client = client.clone();
                            app.status_message = Some(format!("Running {action:?}"));
                            action_task = Some(tokio::spawn(async move {
                                let result = execute_action(&client, &action, context).await;
                                (action, result)
                            }));
                        }
                    }
                }
                AppEvent::InputError(message) => return Err(anyhow::anyhow!(message)),
                AppEvent::Tick => {
                    if poll_task.is_none() {
                        let include_metrics = last_metrics.elapsed() >= Duration::from_secs(10);
                        if include_metrics {
                            last_metrics = std::time::Instant::now();
                        }
                        let include_repos =
                            if let Some(homerun::app::LoginState::Success { ref username }) =
                                app.login_state
                            {
                                app.status_message = Some(format!("Logged in as {username}"));
                                app.login_state = None;
                                true
                            } else {
                                false
                            };
                        let selected = app.selected_runner().map(|runner| SelectedRunner {
                            id: runner.config.id.clone(),
                            busy: runner.state == "busy",
                            job: runner.current_job.clone(),
                            started_at: runner.job_started_at.clone(),
                        });
                        let log_filter = (app.active_tab == homerun::app::Tab::Daemon)
                            .then(|| (app.daemon_log_level.clone(), app.daemon_search.clone()));
                        let client = client.clone();
                        poll_task = Some(tokio::spawn(async move {
                            PollSnapshot::fetch(
                                client,
                                selected,
                                log_filter,
                                include_metrics,
                                include_repos,
                            )
                            .await
                        }));
                    }
                }
                AppEvent::LoginCompleted {
                    device_code,
                    result,
                } => {
                    let current = matches!(&app.login_state, Some(homerun::app::LoginState::Polling { device_code: current, .. }) if current == &device_code);
                    if !current {
                        continue;
                    }
                    if let Some(task) = poll_task.take() {
                        task.abort();
                    }
                    refresh.notify_one();
                    match result {
                        Ok(auth) => {
                            let username = auth
                                .user
                                .as_ref()
                                .map(|user| user.login.clone())
                                .unwrap_or_else(|| "unknown".to_string());
                            app.auth_status = Some(auth);
                            app.login_state = Some(homerun::app::LoginState::Success { username });
                        }
                        Err(message) => {
                            app.login_state = Some(homerun::app::LoginState::Error { message });
                        }
                    }
                }
            }
        }

        if app.should_quit {
            break;
        }
    }

    // Drop the event receiver so background tasks detect the closed channel and exit
    if let Some(task) = poll_task {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = action_task {
        task.abort();
    }
    drop(events);

    // Restore terminal
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

struct SelectedRunner {
    id: String,
    busy: bool,
    job: Option<String>,
    started_at: Option<String>,
}

struct PollSnapshot {
    auth: Result<homerun::client::AuthStatus>,
    runners: Result<Vec<homerun::client::RunnerInfo>>,
    selected: Option<SelectedRunner>,
    steps: Option<Result<homerun::client::StepsResponse>>,
    history: Option<Result<Vec<homerun::client::JobHistoryEntry>>>,
    metrics: Option<Result<homerun::client::MetricsResponse>>,
    repos: Option<Result<Vec<homerun::client::RepoInfo>>>,
    log_filter: Option<(String, String)>,
    logs: Option<Result<Vec<homerun::client::DaemonLogEntry>>>,
}

async fn bounded_poll<T>(future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(8), future).await?
}

impl PollSnapshot {
    async fn fetch(
        client: DaemonClient,
        selected: Option<SelectedRunner>,
        log_filter: Option<(String, String)>,
        include_metrics: bool,
        include_repos: bool,
    ) -> Self {
        let (auth, runners, steps, history, metrics, repos, logs) = tokio::join!(
            bounded_poll(client.auth_status()),
            bounded_poll(client.list_runners()),
            async {
                match selected.as_ref() {
                    Some(selected) if selected.busy => {
                        Some(bounded_poll(client.get_runner_steps(&selected.id)).await)
                    }
                    _ => None,
                }
            },
            async {
                match selected.as_ref() {
                    Some(selected) => {
                        Some(bounded_poll(client.get_job_history(&selected.id)).await)
                    }
                    None => None,
                }
            },
            async {
                if include_metrics {
                    Some(bounded_poll(client.get_metrics()).await)
                } else {
                    None
                }
            },
            async {
                if include_repos {
                    Some(bounded_poll(client.list_repos()).await)
                } else {
                    None
                }
            },
            async {
                match log_filter.as_ref() {
                    Some((level, search)) => Some(
                        bounded_poll(client.get_daemon_logs_recent(
                            Some(level.as_str()),
                            Some(500),
                            (!search.is_empty()).then_some(search.as_str()),
                        ))
                        .await,
                    ),
                    None => None,
                }
            }
        );
        Self {
            auth,
            runners,
            selected,
            steps,
            history,
            metrics,
            repos,
            log_filter,
            logs,
        }
    }

    fn apply(self, app: &mut App) {
        app.auth_status = self.auth.ok();
        match self.runners {
            Ok(runners) => {
                app.daemon_connected = true;
                app.replace_runners(runners);
            }
            Err(error) => {
                app.daemon_connected = false;
                app.status_message = Some(format!("Refresh failed: {error}"));
            }
        }
        let same_runner = self
            .selected
            .as_ref()
            .zip(app.selected_runner())
            .is_some_and(|(requested, current)| requested.id == current.config.id);
        let same_job = self
            .selected
            .as_ref()
            .zip(app.selected_runner())
            .is_some_and(|(requested, current)| {
                requested.busy == (current.state == "busy")
                    && requested.job == current.current_job
                    && requested.started_at == current.job_started_at
            });
        if same_runner {
            if same_job {
                match self.steps {
                    Some(Ok(steps)) => app.selected_runner_steps = Some(steps),
                    Some(Err(error)) => {
                        app.status_message = Some(format!("Steps unavailable: {error}"));
                    }
                    None => app.selected_runner_steps = None,
                }
            }
            match self.history {
                Some(Ok(history)) => app.selected_runner_history = history,
                Some(Err(error)) => {
                    app.status_message = Some(format!("History unavailable: {error}"))
                }
                None => app.selected_runner_history.clear(),
            }
        }
        if let Some(result) = self.metrics {
            match result {
                Ok(metrics) => app.metrics = Some(metrics),
                Err(error) => {
                    app.metrics = None;
                    app.status_message = Some(format!("Metrics unavailable: {error}"));
                }
            }
        }
        if let Some(result) = self.repos {
            match result {
                Ok(repos) => app.repos = repos,
                Err(error) => {
                    app.status_message = Some(format!("Repositories unavailable: {error}"))
                }
            }
        }
        if app.active_tab == homerun::app::Tab::Daemon
            && self.log_filter.as_ref().is_some_and(|(level, search)| {
                level == &app.daemon_log_level && search == &app.daemon_search
            })
        {
            if let Some(result) = self.logs {
                match result {
                    Ok(logs) => {
                        app.daemon_logs = logs;
                        if app.daemon_follow {
                            app.daemon_log_scroll = app.daemon_logs.len().saturating_sub(1);
                        }
                    }
                    Err(error) => app.status_message = Some(format!("Logs unavailable: {error}")),
                }
            }
        }
    }
}

fn start_login_polling(
    event_tx: tokio::sync::mpsc::Sender<AppEvent>,
    device_code: String,
    interval: u64,
) {
    tokio::spawn(async move {
        let request = async {
            let client = DaemonClient::default_socket()?;
            client
                .poll_device_flow(&device_code, interval)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Device flow ended without an authorization result"))
        };
        let result = tokio::select! {
            result = request => result.map_err(|error| error.to_string()),
            _ = event_tx.closed() => return,
        };
        let _ = event_tx
            .send(AppEvent::LoginCompleted {
                device_code,
                result,
            })
            .await;
    });
}

struct ActionContext {
    group_size: usize,
    log_level: String,
    log_search: String,
}

impl ActionContext {
    fn capture(app: &App, action: &Action) -> Self {
        let group_size = match action {
            Action::ScaleUp(id) | Action::ScaleDown(id) => app
                .runners
                .iter()
                .filter(|runner| runner.config.group_id.as_deref() == Some(id.as_str()))
                .count(),
            _ => 0,
        };
        Self {
            group_size,
            log_level: app.daemon_log_level.clone(),
            log_search: app.daemon_search.clone(),
        }
    }
}

enum ActionEffect {
    None,
    Runners(Vec<homerun::client::RunnerInfo>),
    Repos(Vec<homerun::client::RepoInfo>),
    Metrics(homerun::client::MetricsResponse),
    DaemonLogs {
        level: String,
        search: String,
        logs: Vec<homerun::client::DaemonLogEntry>,
    },
    RunnerLogs {
        id: String,
        logs: Vec<homerun::client::LogEntry>,
    },
    DaemonConnected(bool),
    Login(homerun::client::DeviceFlowResponse),
}

fn check_group_response(response: homerun::client::GroupActionResponse) -> Result<ActionEffect> {
    let failures = response
        .results
        .into_iter()
        .filter(|result| !result.success)
        .map(|result| {
            format!(
                "{}: {}",
                result.runner_id,
                result.error.as_deref().unwrap_or("operation failed")
            )
        })
        .collect::<Vec<_>>();
    if !failures.is_empty() {
        anyhow::bail!("Group operation partially failed: {}", failures.join("; "));
    }
    Ok(ActionEffect::None)
}

fn check_scale_response(response: homerun::client::ScaleGroupResponse) -> Result<ActionEffect> {
    if response.actual_count != response.target_count {
        anyhow::bail!(
            "Group scaling incomplete: {} of {} runners; {} busy runners skipped",
            response.actual_count,
            response.target_count,
            response.skipped_busy.len()
        );
    }
    Ok(ActionEffect::None)
}

async fn execute_action(
    client: &DaemonClient,
    action: &Action,
    context: ActionContext,
) -> Result<ActionEffect> {
    match action {
        Action::AddRunner(repo) => client
            .create_runner(&homerun::client::CreateRunnerRequest {
                repo_full_name: repo.clone(),
                name: None,
                labels: None,
                mode: None,
            })
            .await
            .map(|_| ActionEffect::None),
        Action::LoadRunnerLogs(id) => {
            bounded_poll(client.get_runner_logs(id))
                .await
                .map(|logs| ActionEffect::RunnerLogs {
                    id: id.clone(),
                    logs,
                })
        }
        Action::StartRunner(id) => client.start_runner(id).await.map(|_| ActionEffect::None),
        Action::StopRunner(id) => client.stop_runner(id).await.map(|_| ActionEffect::None),
        Action::RestartRunner(id) => client.restart_runner(id).await.map(|_| ActionEffect::None),
        Action::DeleteRunner(id) => client.delete_runner(id).await.map(|_| ActionEffect::None),
        Action::StartGroup(id) => check_group_response(client.start_group(id).await?),
        Action::StopGroup(id) => check_group_response(client.stop_group(id).await?),
        Action::RestartGroup(id) => check_group_response(client.restart_group(id).await?),
        Action::DeleteGroup(id) => check_group_response(client.delete_group(id).await?),
        Action::ScaleUp(id) => check_scale_response(
            client
                .scale_group(id, (context.group_size + 1).min(10) as u8)
                .await?,
        ),
        Action::ScaleDown(id) => check_scale_response(
            client
                .scale_group(id, context.group_size.saturating_sub(1).max(1) as u8)
                .await?,
        ),
        Action::RefreshRunners => bounded_poll(client.list_runners())
            .await
            .map(ActionEffect::Runners),
        Action::RefreshRepos => bounded_poll(client.list_repos())
            .await
            .map(ActionEffect::Repos),
        Action::RefreshMetrics => bounded_poll(client.get_metrics())
            .await
            .map(ActionEffect::Metrics),
        Action::RefreshDaemonLogs => {
            let logs = bounded_poll(client.get_daemon_logs_recent(
                Some(&context.log_level),
                Some(500),
                (!context.log_search.is_empty()).then_some(context.log_search.as_str()),
            ))
            .await?;
            Ok(ActionEffect::DaemonLogs {
                level: context.log_level,
                search: context.log_search,
                logs,
            })
        }
        Action::StartDaemon => homerun::daemon_lifecycle::start_daemon()
            .await
            .map(|_| ActionEffect::DaemonConnected(true)),
        Action::StopDaemon => homerun::daemon_lifecycle::stop_daemon()
            .await
            .map(|_| ActionEffect::DaemonConnected(false)),
        Action::RestartDaemon => homerun::daemon_lifecycle::restart_daemon()
            .await
            .map(|_| ActionEffect::DaemonConnected(true)),
        Action::StartLogin => bounded_poll(client.start_device_flow())
            .await
            .map(ActionEffect::Login),
    }
}

fn apply_action_result(
    app: &mut App,
    action: &Action,
    result: Result<ActionEffect>,
    event_tx: tokio::sync::mpsc::Sender<AppEvent>,
) {
    let effect = match result {
        Ok(effect) => effect,
        Err(error) => {
            let message = error.to_string();
            if *action == Action::StartLogin {
                app.login_state = Some(homerun::app::LoginState::Error {
                    message: message.clone(),
                });
            }
            app.status_message = Some(format!("Error: {message}"));
            return;
        }
    };
    match effect {
        ActionEffect::None => {}
        ActionEffect::Runners(runners) => {
            app.replace_runners(runners);
        }
        ActionEffect::Repos(repos) => app.repos = repos,
        ActionEffect::Metrics(metrics) => app.metrics = Some(metrics),
        ActionEffect::DaemonLogs {
            level,
            search,
            logs,
        } => {
            if level == app.daemon_log_level && search == app.daemon_search {
                app.daemon_logs = logs;
                if app.daemon_follow {
                    app.daemon_log_scroll = app.daemon_logs.len().saturating_sub(1);
                }
            }
        }
        ActionEffect::RunnerLogs { id, logs } => {
            if app
                .selected_runner()
                .is_some_and(|runner| runner.config.id == id)
            {
                app.runner_logs = logs;
                app.show_runner_logs = true;
            }
        }
        ActionEffect::DaemonConnected(connected) => app.daemon_connected = connected,
        ActionEffect::Login(flow) => {
            let device_code = flow.device_code.clone();
            let interval = flow.interval;
            app.login_state = Some(homerun::app::LoginState::Polling {
                device_code: flow.device_code,
                user_code: flow.user_code,
                verification_uri: flow.verification_uri,
                interval,
            });
            start_login_polling(event_tx, device_code, interval);
        }
    }
    app.status_message = Some(format!("{action:?} request succeeded"));
}

#[cfg(test)]
mod action_tests {
    use super::*;
    use homerun::client::{GroupActionResponse, GroupActionResult};

    #[cfg(unix)]
    #[tokio::test]
    async fn normal_poll_reconciles_external_auth_changes_and_daemon_reconnect() {
        use std::sync::{
            atomic::{AtomicU8, Ordering},
            Arc,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("poll.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let state = Arc::new(AtomicU8::new(0));
        let fixture = state.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let fixture = fixture.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        match stream.read_u8().await {
                            Ok(byte) => request.push(byte),
                            Err(_) => return,
                        }
                    }
                    let mode = fixture.load(Ordering::SeqCst);
                    let (status, body) = if mode == 2 {
                        ("503 Service Unavailable", "{}")
                    } else if request.starts_with(b"GET /auth/status ") {
                        if mode == 1 || mode == 3 {
                            (
                                "200 OK",
                                r#"{"authenticated":true,"user":{"login":"fixture","avatar_url":""}}"#,
                            )
                        } else {
                            ("200 OK", r#"{"authenticated":false,"user":null}"#)
                        }
                    } else {
                        ("200 OK", "[]")
                    };
                    let response = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{body}", body.len());
                    stream.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        let mut app = App::new();
        for mode in [0, 1, 0, 2, 3] {
            state.store(mode, Ordering::SeqCst);
            let client = DaemonClient::new(socket.clone());
            PollSnapshot::fetch(client, None, None, false, false)
                .await
                .apply(&mut app);
            assert_eq!(app.daemon_connected, mode != 2);
            assert_eq!(
                app.auth_status.as_ref().map(|auth| auth.authenticated),
                if mode == 2 {
                    None
                } else {
                    Some(mode == 1 || mode == 3)
                }
            );
        }
        server.abort();
    }

    #[test]
    fn partially_failed_group_operation_is_not_success() {
        let response = GroupActionResponse {
            group_id: "group".into(),
            results: vec![
                GroupActionResult {
                    runner_id: "one".into(),
                    success: true,
                    error: None,
                },
                GroupActionResult {
                    runner_id: "two".into(),
                    success: false,
                    error: Some("offline".into()),
                },
            ],
        };
        assert!(check_group_response(response).is_err());
    }
}
