use anyhow::Result;
use clap::Parser;
use homerund::logging::{DaemonLogLayer, DaemonLogState};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "homerund",
    about = "HomeRun daemon — manages GitHub Actions self-hosted runners",
    version
)]
struct Cli {
    /// Exercise isolated daemon state and native IPC without touching user data.
    #[arg(long, value_name = "NEW_DIRECTORY")]
    package_smoke: Option<std::path::PathBuf>,
    /// Remove the LaunchAgent from an external process, without running a daemon.
    #[cfg(target_os = "macos")]
    #[arg(long)]
    uninstall_service: bool,
    #[cfg(windows)]
    #[arg(long, hide = true, num_args = 2, value_names = ["SCOPE", "PID"])]
    native_job_guardian: Option<Vec<String>>,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Parse CLI args (handles --version and --help automatically)
    let _cli = Cli::parse();
    #[cfg(target_os = "macos")]
    if _cli.uninstall_service {
        return homerund::platform::service::uninstall_daemon_service();
    }

    #[cfg(windows)]
    if let Some(args) = _cli.native_job_guardian.as_ref() {
        let pid = args[1].parse::<u32>()?;
        return homerund::platform::process::run_native_job_guardian(&args[0], pid).await;
    }

    if let Some(directory) = _cli.package_smoke {
        return homerund::server::package_smoke(directory).await;
    }

    let mut config = homerund::config::Config::try_default()?;
    // Secure the default state directory before reading any existing
    // configuration or binding an IPC endpoint within it.
    config.ensure_private_base_dir()?;
    let config_path = config.config_path();
    match std::fs::symlink_metadata(&config_path) {
        Ok(_) => match homerund::config::Config::load(&config_path) {
            Ok(saved) => config = saved,
            Err(error) => return Err(error.context("Cannot load existing configuration")),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    config.ensure_dirs()?;

    let instance = homerund::server::acquire_instance_lock(&config)?;
    let daemon_log_state = DaemonLogState::new(&config.log_dir());
    let runtime = tokio::runtime::Handle::current();

    let fmt_layer = tracing_subscriber::fmt::layer();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let (daemon_layer, log_drain) = DaemonLogLayer::new(daemon_log_state.clone(), runtime);

    tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .with(daemon_layer)
        .init();

    tracing::info!("HomeRun daemon starting...");
    let result = homerund::server::serve(config, daemon_log_state, &instance).await;
    if let Err(error) = log_drain.flush().await {
        eprintln!("Cannot flush daemon log queue: {error:#}");
    }
    result
}
