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
        app.runners = runners;
        app.rebuild_display_items();
    }
    if let Ok(auth) = bounded_poll(client.auth_status()).await {
        app.auth_status = Some(auth);
    }
    if let Ok(metrics) = bounded_poll(client.get_metrics()).await {
        app.metrics = Some(metrics);
    }

    // Auto-start device flow if not authenticated
    let auto_login =
        !app.auth_status.as_ref().is_some_and(|a| a.authenticated) && app.daemon_connected;

    // Set up terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let _terminal_restore = TerminalRestoreGuard;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Start event loop — get both sender and receiver
    let tick_rate = Duration::from_millis(2000);
    let (event_tx, mut events, refresh) = start_event_loop(tick_rate)?;

    // Try to connect WebSocket for real-time updates
    if let Ok(ws_read) = bounded_poll(client.connect_events()).await {
        start_ws_forwarding(event_tx.clone(), refresh.clone(), ws_read);
    }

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
    loop {
        terminal.draw(|f| ui::draw(f, &app))?;

        let event = tokio::select! {
            event = events.recv() => event,
            _ = refresh.notified(), if poll_task.is_none() => Some(AppEvent::Tick),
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
                        if let Some(task) = poll_task.take() {
                            task.abort();
                        }
                        handle_action(&client, &mut app, action, event_tx.clone()).await;
                        refresh.notify_one();
                    }
                }
                AppEvent::InputError(message) => return Err(anyhow::anyhow!(message)),
                AppEvent::Tick => {
                    if poll_task.is_none() {
                        let include_metrics = last_metrics.elapsed() >= Duration::from_secs(10);
                        if include_metrics {
                            last_metrics = std::time::Instant::now();
                        }
                        let include_repos = if let Some(homerun::app::LoginState::Success { ref username }) = app.login_state {
                            app.status_message = Some(format!("Logged in as {username}"));
                            app.login_state = None;
                            true
                        } else {
                            false
                        };
                        let selected = app.selected_runner().map(|runner| (runner.config.id.clone(), runner.state == "busy"));
                        let log_filter = (app.active_tab == homerun::app::Tab::Daemon)
                            .then(|| (app.daemon_log_level.clone(), app.daemon_search.clone()));
                        let client = client.clone();
                        poll_task = Some(tokio::spawn(async move {
                            PollSnapshot::fetch(client, selected, log_filter, include_metrics, include_repos).await
                        }));
                    }
                }
                AppEvent::LoginCompleted(result) => match result {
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
                },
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
    drop(events);

    // Restore terminal
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

struct PollSnapshot {
    runners: Result<Vec<homerun::client::RunnerInfo>>,
    selected: Option<String>,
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
        selected: Option<(String, bool)>,
        log_filter: Option<(String, String)>,
        include_metrics: bool,
        include_repos: bool,
    ) -> Self {
        let (runners, steps, history, metrics, repos, logs) = tokio::join!(
            bounded_poll(client.list_runners()),
            async {
                match selected.as_ref() {
                    Some((id, true)) => Some(bounded_poll(client.get_runner_steps(id)).await),
                    _ => None,
                }
            },
            async {
                match selected.as_ref() {
                    Some((id, _)) => Some(bounded_poll(client.get_job_history(id)).await),
                    None => None,
                }
            },
            async {
                if include_metrics { Some(bounded_poll(client.get_metrics()).await) } else { None }
            },
            async {
                if include_repos { Some(bounded_poll(client.list_repos()).await) } else { None }
            },
            async {
                match log_filter.as_ref() {
                    Some((level, search)) => Some(bounded_poll(client.get_daemon_logs_recent(
                        Some(level.as_str()),
                        Some(500),
                        (!search.is_empty()).then_some(search.as_str()),
                    )).await),
                    None => None,
                }
            }
        );
        Self { runners, selected: selected.map(|(id, _)| id), steps, history, metrics, repos, log_filter, logs }
    }

    fn apply(self, app: &mut App) {
        match self.runners {
            Ok(runners) => {
                app.daemon_connected = true;
                app.runners = runners;
                app.selected_runner_index = app.selected_runner_index.min(app.runners.len().saturating_sub(1));
                app.rebuild_display_items();
            }
            Err(error) => {
                app.daemon_connected = false;
                app.status_message = Some(format!("Refresh failed: {error}"));
            }
        }
        let current = app.selected_runner().map(|runner| runner.config.id.as_str());
        if current == self.selected.as_deref() {
            match self.steps {
                Some(Ok(steps)) => app.selected_runner_steps = Some(steps),
                Some(Err(error)) => app.status_message = Some(format!("Steps unavailable: {error}")),
                None => app.selected_runner_steps = None,
            }
            match self.history {
                Some(Ok(history)) => app.selected_runner_history = history,
                Some(Err(error)) => app.status_message = Some(format!("History unavailable: {error}")),
                None => app.selected_runner_history.clear(),
            }
        }
        if let Some(result) = self.metrics {
            match result {
                Ok(metrics) => app.metrics = Some(metrics),
                Err(error) => app.status_message = Some(format!("Metrics unavailable: {error}")),
            }
        }
        if let Some(result) = self.repos {
            match result {
                Ok(repos) => app.repos = repos,
                Err(error) => app.status_message = Some(format!("Repositories unavailable: {error}")),
            }
        }
        if app.active_tab == homerun::app::Tab::Daemon
            && self.log_filter.as_ref().is_some_and(|(level, search)| level == &app.daemon_log_level && search == &app.daemon_search)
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
        let client = match DaemonClient::default_socket() {
            Ok(client) => client,
            Err(error) => {
                let _ = event_tx.send(AppEvent::LoginCompleted(Err(error.to_string()))).await;
                return;
            }
        };
        loop {
            match client.poll_device_flow(&device_code, interval).await {
                Ok(Some(auth)) => {
                    let _ = event_tx.send(AppEvent::LoginCompleted(Ok(auth))).await;
                    break;
                }
                Ok(None) => continue,
                Err(error) => {
                    let _ = event_tx.send(AppEvent::LoginCompleted(Err(error.to_string()))).await;
                    break;
                }
            }
        }
    });
}

async fn handle_action(
    client: &DaemonClient,
    app: &mut App,
    action: Action,
    event_tx: tokio::sync::mpsc::Sender<AppEvent>,
) {
    let result: anyhow::Result<()> = match &action {
        Action::AddRunner(repo) => client
            .create_runner(&homerun::client::CreateRunnerRequest {
                repo_full_name: repo.clone(),
                name: None,
                labels: None,
                mode: None,
            })
            .await
            .map(|_| ()),
        Action::LoadRunnerLogs(id) => client.get_runner_logs(id).await.map(|logs| {
            app.runner_logs = logs;
            app.show_runner_logs = true;
        }),
        Action::StartRunner(id) => client.start_runner(id).await,
        Action::StopRunner(id) => client.stop_runner(id).await,
        Action::RestartRunner(id) => client.restart_runner(id).await,
        Action::DeleteRunner(id) => client.delete_runner(id).await,
        Action::StartGroup(gid) => client.start_group(gid).await.map(|_| ()),
        Action::StopGroup(gid) => client.stop_group(gid).await.map(|_| ()),
        Action::RestartGroup(gid) => client.restart_group(gid).await.map(|_| ()),
        Action::DeleteGroup(gid) => client.delete_group(gid).await.map(|_| ()),
        Action::ScaleUp(gid) => {
            let runners = app
                .runners
                .iter()
                .filter(|r| r.config.group_id.as_deref() == Some(gid))
                .count();
            let target = (runners + 1).min(10) as u8;
            client.scale_group(gid, target).await.map(|_| ())
        }
        Action::ScaleDown(gid) => {
            let runners = app
                .runners
                .iter()
                .filter(|r| r.config.group_id.as_deref() == Some(gid))
                .count();
            let target = runners.saturating_sub(1).max(1) as u8;
            client.scale_group(gid, target).await.map(|_| ())
        }
        Action::RefreshRunners => {
            if let Ok(runners) = client.list_runners().await {
                app.runners = runners;
                app.rebuild_display_items();
            }
            Ok(())
        }
        Action::RefreshRepos => {
            if let Ok(repos) = client.list_repos().await {
                app.repos = repos;
            }
            Ok(())
        }
        Action::RefreshMetrics => {
            if let Ok(metrics) = client.get_metrics().await {
                app.metrics = Some(metrics);
            }
            Ok(())
        }
        Action::RefreshDaemonLogs => {
            refresh_daemon_logs(client, app).await;
            Ok(())
        }
        Action::StartDaemon => {
            match homerun::daemon_lifecycle::start_daemon().await {
                Ok(()) => {
                    app.daemon_connected = true;
                    if let Ok(runners) = client.list_runners().await {
                        app.runners = runners;
                        app.rebuild_display_items();
                    }
                }
                Err(e) => {
                    app.status_message = Some(format!("Error: {e}"));
                }
            }
            Ok(())
        }
        Action::StopDaemon => {
            match homerun::daemon_lifecycle::stop_daemon().await {
                Ok(()) => app.daemon_connected = false,
                Err(e) => {
                    app.status_message = Some(format!("Error: {e}"));
                }
            }
            Ok(())
        }
        Action::RestartDaemon => {
            match homerun::daemon_lifecycle::restart_daemon().await {
                Ok(()) => {
                    app.daemon_connected = true;
                    if let Ok(runners) = client.list_runners().await {
                        app.runners = runners;
                        app.rebuild_display_items();
                    }
                }
                Err(e) => {
                    app.status_message = Some(format!("Error: {e}"));
                }
            }
            Ok(())
        }
        Action::StartLogin => {
            match client.start_device_flow().await {
                Ok(flow) => {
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
                Err(e) => {
                    app.login_state = Some(homerun::app::LoginState::Error {
                        message: e.to_string(),
                    });
                }
            }
            Ok(())
        }
    };

    match result {
        Ok(_) => {
            app.status_message = Some(format!("{:?} succeeded", action));
            // Refresh runners after any runner/group mutation action
            match &action {
                Action::AddRunner(_)
                | Action::StartRunner(_)
                | Action::StopRunner(_)
                | Action::RestartRunner(_)
                | Action::DeleteRunner(_)
                | Action::StartGroup(_)
                | Action::StopGroup(_)
                | Action::RestartGroup(_)
                | Action::DeleteGroup(_)
                | Action::ScaleUp(_)
                | Action::ScaleDown(_) => {
                    if let Ok(runners) = client.list_runners().await {
                        app.runners = runners;
                        if app.selected_runner_index >= app.runners.len() && !app.runners.is_empty()
                        {
                            app.selected_runner_index = app.runners.len() - 1;
                        }
                        app.rebuild_display_items();
                    }
                }
                _ => {}
            }
        }
        Err(e) => {
            app.status_message = Some(format!("Error: {e}"));
        }
    }
}

async fn refresh_daemon_logs(client: &DaemonClient, app: &mut App) {
    let level = Some(app.daemon_log_level.as_str());
    let search = if app.daemon_search.is_empty() {
        None
    } else {
        Some(app.daemon_search.as_str())
    };
    if let Ok(logs) = client
        .get_daemon_logs_recent(level, Some(500), search)
        .await
    {
        let was_following = app.daemon_follow;
        app.daemon_logs = logs;
        if was_following && !app.daemon_logs.is_empty() {
            app.daemon_log_scroll = app.daemon_logs.len().saturating_sub(1);
        }
    }
}
