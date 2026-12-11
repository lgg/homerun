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
struct Cli {}

#[tokio::main]
async fn main() -> Result<()> {
    // Parse CLI args (handles --version and --help automatically)
    Cli::parse();

    let mut config = homerund::config::Config::try_default()?;
    let config_path = config.config_path();
    if config_path.try_exists()? {
        match homerund::config::Config::load(&config_path) {
            Ok(saved) => config = saved,
            Err(error) => return Err(error.context("Cannot load existing configuration")),
        }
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
