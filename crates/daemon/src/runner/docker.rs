//! Docker-backed runner execution (`RunnerMode::Container`).
//!
//! Mirrors the shape of `runner::process` (configure/start, stop, remove) so
//! `runner::mod`'s lifecycle code — state machine, stdout line parsing,
//! ProcessHandle stop/monitor plumbing — only branches at the exact spawn
//! and monitor steps, not throughout.
//!
//! The runner binary is never baked into the image: `runner::binary`
//! downloads the Linux build into the shared cache exactly as it does for
//! native runners, `copy_dir_recursive` copies it into the runner's own
//! `work_dir` (also unchanged), and this module bind-mounts that per-runner
//! `work_dir` into the container. A container base image only needs an OS +
//! toolchain — this is what keeps a small set of first-party images (or any
//! user-supplied image) usable without runner-specific baking.

use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use anyhow::{Context, Result};
use bollard::container::LogOutput;
use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder, StatsOptionsBuilder, StopContainerOptionsBuilder,
    WaitContainerOptionsBuilder,
};
use bollard::Docker;
use futures::StreamExt;
use tokio::io::{duplex, AsyncRead, AsyncWriteExt};

/// Container path the runner's per-runner work_dir is bind-mounted at.
const WORKSPACE: &str = "/workspace";

/// Bootstrap script run inside the container. Values are threaded in via
/// environment variables (not interpolated into this string) so untrusted
/// runner names/labels can never affect what the shell executes.
const CONFIGURE_SCRIPT: &str = r#"set -e
cd /workspace
rm -f .runner .runner_migrated .credentials .credentials_rsaparams
./config.sh --url "$HOMERUN_RUNNER_URL" --token "$HOMERUN_RUNNER_TOKEN" --name "$HOMERUN_RUNNER_NAME" --labels "$HOMERUN_RUNNER_LABELS" --unattended --replace
"#;
const RUN_SCRIPT: &str = "cd /workspace && exec ./run.sh";

/// A running (or exited) container-backed runner process.
pub struct ContainerProcess {
    pub container_id: String,
    pub stdout: Pin<Box<dyn AsyncRead + Send>>,
    pub stderr: Pin<Box<dyn AsyncRead + Send>>,
    pub(super) telemetry: [tokio::sync::watch::Receiver<LogHealth>; 2],
}

/// Connects to the local Docker engine (Unix socket on macOS/Linux, named
/// pipe on Windows — `bollard` picks the right transport for the host).
pub fn connect() -> Result<Docker> {
    Docker::connect_with_local_defaults()
        .context("Failed to connect to Docker. Is Docker Desktop (or the Docker daemon) running?")
}

/// Preflight check used to gate the "Container" runner mode in the UI.
pub async fn docker_status() -> Result<()> {
    let docker = connect()?;
    docker
        .ping()
        .await
        .context("Docker daemon did not respond to ping")?;
    Ok(())
}

/// Pulls `image` if not already present locally, then creates and starts a
/// container running the given runner's `config.sh`/`run.sh` against
/// `work_dir` (already populated with the cached runner binary by the
/// caller, exactly as the native path populates it).
#[allow(clippy::too_many_arguments)]
pub async fn configure_and_start_container(
    docker: &Docker,
    work_dir: &Path,
    image: &str,
    url: &str,
    token: &str,
    name: &str,
    labels: &[String],
    extra_env: &[(String, String)],
) -> Result<ContainerProcess> {
    validate_extra_env(extra_env)?;
    let labels_str = labels.join(",");
    let helper_env = vec![
        "RUNNER_ALLOW_RUNASROOT=1".to_string(),
        format!("HOMERUN_RUNNER_URL={url}"),
        format!("HOMERUN_RUNNER_TOKEN={token}"),
        format!("HOMERUN_RUNNER_NAME={name}"),
        format!("HOMERUN_RUNNER_LABELS={labels_str}"),
    ];
    let helper_id = create_and_start(
        docker,
        work_dir,
        image,
        &format!("homerun-configure-{name}"),
        helper_env,
        vec![CONFIGURE_SCRIPT.to_string()],
    )
    .await
    .context("Failed to start runner registration helper")?;
    finish_helper(docker, &helper_id, "registration").await?;
    // The registration credential is not passed to the long-lived container.
    let env = runtime_env(extra_env);
    let container_id = create_and_start(
        docker,
        work_dir,
        image,
        &format!("homerun-runner-{name}"),
        env,
        vec![RUN_SCRIPT.to_string()],
    )
    .await
    .with_context(|| format!("Failed to create/start container for runner '{name}'"))?;
    if let Err(error) = wait_until_listening(docker, &container_id).await {
        if let Err(cleanup) = remove_container(docker, &container_id).await {
            anyhow::bail!(
                "Runner did not become ready: {error:#}; container cleanup failed: {cleanup:#}"
            );
        }
        return Err(error);
    }

    let stdout = spawn_log_channel(docker.clone(), container_id.clone(), true);
    let stderr = spawn_log_channel(docker.clone(), container_id.clone(), false);
    let telemetry = [stdout.health.clone(), stderr.health.clone()];

    Ok(ContainerProcess {
        container_id,
        stdout: Box::pin(stdout),
        stderr: Box::pin(stderr),
        telemetry,
    })
}

pub(super) fn validate_extra_env(extra_env: &[(String, String)]) -> Result<()> {
    let mut keys = std::collections::HashSet::new();
    for (key, value) in extra_env {
        if key.is_empty()
            || !key
                .bytes()
                .enumerate()
                .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
            || value.contains('\0')
        {
            anyhow::bail!("Invalid runner environment variable");
        }
        let normalized = key.to_ascii_uppercase();
        if normalized.starts_with("HOMERUN_")
            || normalized == "RUNNER_ALLOW_RUNASROOT"
            || !keys.insert(normalized)
        {
            anyhow::bail!("Reserved or duplicate runner environment variable: {key}");
        }
    }
    Ok(())
}

pub(super) fn validate_container_environment(config: &super::types::ContainerConfig) -> Result<()> {
    for (name, _) in &config.extra_env {
        if super::types::sensitive_environment_name(name) {
            anyhow::bail!("Sensitive environment variable {name} must use secret_env");
        }
    }
    let mut combined = config.extra_env.clone();
    for (key, reference) in &config.secret_env {
        if !crate::auth::keychain::valid_container_secret_name(reference) {
            anyhow::bail!("Invalid container secret reference for {key}");
        }
        combined.push((key.clone(), String::new()));
    }
    validate_extra_env(&combined)
}

/// Prepare a legacy configuration without mutating its plaintext source.
/// Stable per-runner references make a crash between keychain and JSON writes
/// retryable. Never replace a different pre-existing credential.
pub(super) async fn migrate_legacy_environment(
    runner_id: &str,
    config: &super::types::ContainerConfig,
    store: &crate::auth::keychain::ContainerSecretStore,
) -> Result<Option<super::types::ContainerConfig>> {
    use sha2::{Digest, Sha256};
    let mut next = config.clone();
    let mut legacy = Vec::new();
    next.extra_env.retain(|(name, value)| {
        if super::types::sensitive_environment_name(name) {
            legacy.push((name.clone(), value.clone()));
            false
        } else {
            true
        }
    });
    if legacy.is_empty() {
        return Ok(None);
    }
    let mut credentials = Vec::new();
    for (name, value) in legacy {
        let digest = Sha256::digest(
            format!(
                "{}:{}:{}",
                runner_id.len(),
                runner_id,
                name.to_ascii_uppercase()
            )
            .as_bytes(),
        );
        let reference = format!("legacy-{:x}", digest);
        next.secret_env.push((name, reference.clone()));
        credentials.push((reference, value));
    }
    // Validate the entire destination and every value before writing anything.
    validate_container_environment(&next)?;
    for (reference, value) in &credentials {
        crate::auth::keychain::validate_container_secret(reference, value)?;
    }
    for (reference, value) in credentials {
        match store
            .get(&reference)
            .await
            .context("Cannot inspect legacy migration credential")?
        {
            Some(existing) => anyhow::ensure!(
                existing == value,
                "Legacy migration credential conflicts with existing secure value"
            ),
            None => store
                .put(&reference, &value)
                .await
                .context("Cannot save legacy migration credential")?,
        }
        anyhow::ensure!(
            store.get(&reference).await?.as_deref() == Some(value.as_str()),
            "Cannot verify migrated credential"
        );
    }
    Ok(Some(next))
}

pub(super) async fn resolve_container_environment(
    config: &super::types::ContainerConfig,
    store: &crate::auth::keychain::ContainerSecretStore,
) -> Result<Vec<(String, String)>> {
    validate_container_environment(config)?;
    let mut resolved = config.extra_env.clone();
    for (key, reference) in &config.secret_env {
        let value = store
            .get(reference)
            .await
            .map_err(|_| anyhow::anyhow!("Cannot access stored container secret for {key}"))?
            .with_context(|| format!("Missing stored container secret for {key}"))?;
        if value.is_empty() || value.contains('\0') {
            anyhow::bail!("Invalid stored container secret for {key}");
        }
        resolved.push((key.clone(), value));
    }
    validate_extra_env(&resolved)?;
    Ok(resolved)
}

fn runtime_env(extra_env: &[(String, String)]) -> Vec<String> {
    let mut env = vec!["RUNNER_ALLOW_RUNASROOT=1".to_string()];
    env.extend(
        extra_env
            .iter()
            .map(|(key, value)| format!("{key}={value}")),
    );
    env
}

async fn finish_helper(docker: &Docker, id: &str, operation: &str) -> Result<()> {
    let waited = tokio::time::timeout(Duration::from_secs(120), wait_container(docker, id)).await;
    let cleanup = remove_container(docker, id).await;
    if let Err(error) = cleanup {
        anyhow::bail!("Cannot remove {operation} helper container: {error:#}");
    }
    let code = waited
        .context("Runner configuration helper timed out")??
        .context("Helper disappeared without a confirmed exit code")?;
    if code != 0 {
        anyhow::bail!("Runner {operation} helper exited with code {code}");
    }
    Ok(())
}

fn listening_line(line: &str) -> bool {
    let line = line.trim();
    line == "Listening for Jobs" || line.ends_with("Z: Listening for Jobs")
}

async fn wait_until_listening(docker: &Docker, id: &str) -> Result<()> {
    wait_until_listening_with_timeout(docker, id, Duration::from_secs(90)).await
}

async fn wait_until_listening_with_timeout(
    docker: &Docker,
    id: &str,
    timeout: Duration,
) -> Result<()> {
    tokio::time::timeout(timeout, async {
        let options = LogsOptionsBuilder::new()
            .follow(true)
            .stdout(true)
            .stderr(true)
            .build();
        let mut stream = docker.logs(id, Some(options));
        let mut pending = Vec::new();
        let mut overflow = false;
        while let Some(frame) = stream.next().await {
            if let LogOutput::StdOut { message } =
                frame.map_err(|error| safe_container_error("readiness logs", id, &error))?
            {
                for byte in message {
                    if byte == b'\n' {
                        if !overflow && std::str::from_utf8(&pending).is_ok_and(listening_line) {
                            let container =
                                docker.inspect_container(id, None).await.map_err(|error| {
                                    safe_container_error("readiness inspection", id, &error)
                                })?;
                            anyhow::ensure!(
                                container.state.as_ref().and_then(|state| state.running)
                                    == Some(true),
                                "Container exited before readiness was confirmed"
                            );
                            return Ok(());
                        }
                        pending.clear();
                        overflow = false;
                    } else if pending.len() < 4096 {
                        pending.push(byte);
                    } else {
                        overflow = true;
                    }
                }
            }
        }
        anyhow::bail!("Container log stream ended before runner readiness was confirmed")
    })
    .await
    .context("Timed out waiting for runner to listen for jobs")?
}

async fn stop_named_container(docker: &Docker, name: &str, work_dir: &Path) -> Result<()> {
    let container = match docker.inspect_container(name, None).await {
        Ok(container) => container,
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => return Ok(()),
        Err(error) => return Err(error).context("Cannot inspect previous container"),
    };
    let expected = format!("{}:{}", work_dir.to_string_lossy(), WORKSPACE);
    let belongs_to_runner = container
        .host_config
        .as_ref()
        .and_then(|config| config.binds.as_ref())
        .is_some_and(|binds| binds.iter().any(|bind| bind == &expected));
    if !belongs_to_runner {
        anyhow::bail!("Container name {name} is occupied by a container not owned by this runner");
    }
    let id = container.id.context("Existing container has no ID")?;
    stop_container(docker, &id, Duration::from_secs(10)).await
}

pub async fn stop_existing_runner(docker: &Docker, name: &str, work_dir: &Path) -> Result<()> {
    stop_named_container(docker, &format!("homerun-configure-{name}"), work_dir).await?;
    stop_named_container(docker, &format!("homerun-runner-{name}"), work_dir).await
}

/// Stops the container (Docker sends SIGTERM, waits up to `timeout`, then
/// SIGKILLs — the same graceful-then-force semantics the native path
/// implements manually) and removes it.
pub async fn stop_container(docker: &Docker, container_id: &str, timeout: Duration) -> Result<()> {
    let options = StopContainerOptionsBuilder::new()
        .t(timeout.as_secs() as i32)
        .build();
    match docker.stop_container(container_id, Some(options)).await {
        Ok(()) => {}
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 304 | 404,
            ..
        }) => {}
        Err(error) => return Err(error).context("Failed to stop container"),
    }
    remove_container(docker, container_id).await
}

/// Force-remove a container. A confirmed missing container is already removed.
pub async fn remove_container(docker: &Docker, container_id: &str) -> Result<()> {
    let options = RemoveContainerOptionsBuilder::new().force(true).build();
    match docker.remove_container(container_id, Some(options)).await {
        Ok(()) => Ok(()),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(()),
        Err(error) => Err(error).context("Failed to remove container"),
    }
}

/// Runs `config.sh remove --token <token>` in a short-lived helper
/// container against the same bind-mounted `work_dir`, then removes the
/// helper container. A non-zero config-script exit is returned to the caller:
/// local deletion must not silently leave a stale runner registered on GitHub.
pub async fn deregister(docker: &Docker, work_dir: &Path, image: &str, token: &str) -> Result<()> {
    // config.sh remove hits the same root guard as config.sh/run.sh.
    let env = vec![
        "RUNNER_ALLOW_RUNASROOT=1".to_string(),
        format!("HOMERUN_RUNNER_TOKEN={token}"),
    ];
    let cmd = vec![
        "cd /workspace && exec ./config.sh remove --token \"$HOMERUN_RUNNER_TOKEN\"".to_string(),
    ];
    let name = format!("homerun-deregister-{}", uuid::Uuid::new_v4());

    let container_id = create_and_start(docker, work_dir, image, &name, env, cmd)
        .await
        .context("Failed to start runner deregistration container")?;
    finish_helper(docker, &container_id, "deregistration").await
}

/// Pulls `image` if needed, creates a container bind-mounting `work_dir` at
/// `/workspace` with a `/bin/bash -c <cmd>` entrypoint, and starts it.
/// Shared by the long-lived runner container and the one-shot deregister
/// helper.
async fn create_and_start(
    docker: &Docker,
    work_dir: &Path,
    image: &str,
    container_name: &str,
    env: Vec<String>,
    cmd: Vec<String>,
) -> Result<String> {
    let (image_id, arch) = resolve_runner_image(docker, image).await?;
    let platform = match arch {
        "x64" => "linux/amd64",
        "arm64" => "linux/arm64",
        _ => anyhow::bail!("Unsupported runner platform"),
    };

    // Never remove an unrelated container solely because its name matches.
    stop_named_container(docker, container_name, work_dir).await?;

    let bind = format!("{}:{}", work_dir.to_string_lossy(), WORKSPACE);
    let body = ContainerCreateBody {
        image: Some(image_id),
        working_dir: Some(WORKSPACE.to_string()),
        entrypoint: Some(vec!["/bin/bash".to_string(), "-c".to_string()]),
        cmd: Some(cmd),
        env: Some(env),
        host_config: Some(HostConfig {
            binds: Some(vec![bind]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let options = CreateContainerOptionsBuilder::new()
        .name(container_name)
        .platform(platform)
        .build();

    let created = docker
        .create_container(Some(options), body)
        .await
        .map_err(|error| safe_container_error("create", container_name, &error))?;

    if let Err(error) = docker.start_container(&created.id, None).await {
        if remove_container(docker, &created.id).await.is_err() {
            tracing::error!(container_id = %created.id, "Cannot remove failed container");
        }
        return Err(safe_container_error("start", container_name, &error));
    }

    Ok(created.id)
}

// Engine error bodies may echo environment values from a create request.
fn safe_container_error(
    operation: &str,
    name: &str,
    error: &bollard::errors::Error,
) -> anyhow::Error {
    match error {
        bollard::errors::Error::DockerResponseServerError { status_code, .. } => {
            anyhow::anyhow!("Failed to {operation} container '{name}': HTTP {status_code}")
        }
        _ => anyhow::anyhow!("Failed to {operation} container '{name}'"),
    }
}

/// CPU/memory usage for a single container, shaped to match
/// `metrics::RunnerMetrics` so the API layer can merge native and
/// container-backed runners into one list.
pub struct ContainerStats {
    pub cpu_percent: f64,
    pub memory_bytes: u64,
}

/// Docker's CPU-percent formula: the fraction of total system CPU time the
/// container consumed over the sample interval, scaled to the number of cores.
/// `(cpu_delta / system_delta) * online_cpus * 100` — one fully-busy core = 100%.
/// Uses saturating subtraction so a counter reset can't produce a negative
/// delta, and returns 0 when no system time elapsed (avoids NaN/inf).
fn compute_cpu_percent(
    cpu_total: u64,
    precpu_total: u64,
    system_total: u64,
    presystem_total: u64,
    online_cpus: u32,
) -> f64 {
    let cpu_delta = cpu_total.saturating_sub(precpu_total) as f64;
    let system_delta = system_total.saturating_sub(presystem_total) as f64;
    let online = online_cpus.max(1) as f64;
    if system_delta > 0.0 {
        (cpu_delta / system_delta) * online * 100.0
    } else {
        0.0
    }
}

/// Current CPU/memory usage for a container, using the same CPU-percent formula
/// as `docker stats`: `(cpu_delta / system_delta) * online_cpus * 100`.
///
/// Streams two stat frames instead of a single one-shot read. A one-shot read
/// leaves `precpu_stats` zeroed, so its delta spans the container's whole
/// lifetime — a lifetime average, not current usage. The second streamed
/// frame's `precpu` is the first frame, giving a real (~1s) interval. Callers
/// fetch containers' stats concurrently, so the ~1s wait is paid once overall.
pub async fn container_stats(docker: &Docker, container_id: &str) -> Result<ContainerStats> {
    let options = StatsOptionsBuilder::new().stream(true).build();
    let mut stream = docker.stats(container_id, Some(options));

    // Discard the first frame (zeroed precpu); keep the second (valid precpu).
    let _first = stream
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("no stats returned for container {container_id}"))?
        .with_context(|| format!("Failed to fetch stats for container {container_id}"))?;
    let response = stream
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("stats stream ended early for container {container_id}"))?
        .with_context(|| format!("Failed to fetch stats for container {container_id}"))?;

    let memory_bytes = response
        .memory_stats
        .as_ref()
        .and_then(|m| m.usage)
        .context("Container stats missing memory usage")?;
    let cpu = response.cpu_stats.as_ref().context("Missing CPU stats")?;
    let precpu = response
        .precpu_stats
        .as_ref()
        .context("Missing previous CPU stats")?;
    let total = |s: &bollard::models::ContainerCpuStats| {
        s.cpu_usage
            .as_ref()
            .and_then(|u| u.total_usage)
            .context("Missing container CPU usage")
    };
    let cpu_percent = compute_cpu_percent(
        total(cpu)?,
        total(precpu)?,
        cpu.system_cpu_usage.context("Missing system CPU usage")?,
        precpu
            .system_cpu_usage
            .context("Missing previous system CPU usage")?,
        cpu.online_cpus
            .filter(|count| *count > 0)
            .or_else(|| {
                cpu.cpu_usage
                    .as_ref()
                    .and_then(|usage| usage.percpu_usage.as_ref())
                    .and_then(|usage| u32::try_from(usage.len()).ok())
                    .filter(|count| *count > 0)
            })
            .context("Missing online CPU count")?,
    );

    Ok(ContainerStats {
        cpu_percent,
        memory_bytes,
    })
}

/// Wait for a confirmed exit. A missing container has no known exit code.
pub async fn wait_container(docker: &Docker, container_id: &str) -> Result<Option<i64>> {
    let options = WaitContainerOptionsBuilder::new()
        .condition("not-running")
        .build();
    let mut stream = docker.wait_container(container_id, Some(options));
    match stream.next().await {
        Some(Ok(response)) => Ok(Some(response.status_code)),
        Some(Err(e)) => {
            // DockerContainerWaitError still carries the real exit code.
            match e {
                bollard::errors::Error::DockerContainerWaitError { code, .. } => Ok(Some(code)),
                bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                } => Ok(None),
                error => Err(error).context("Failed waiting for container to exit"),
            }
        }
        None => anyhow::bail!("Container wait ended without an exit status"),
    }
}

fn linux_runner_arch(os: Option<&str>, architecture: Option<&str>) -> Result<&'static str> {
    anyhow::ensure!(os == Some("linux"), "Runner container image must use Linux");
    match architecture {
        Some("amd64" | "x86_64") => Ok("x64"),
        Some("arm64" | "aarch64") => Ok("arm64"),
        other => anyhow::bail!("Unsupported container image architecture: {other:?}"),
    }
}

pub async fn resolve_runner_image(docker: &Docker, image: &str) -> Result<(String, &'static str)> {
    pull_image(docker, image).await?;
    let info = docker
        .inspect_image(image)
        .await
        .context("Cannot inspect runner image platform")?;
    let arch = linux_runner_arch(info.os.as_deref(), info.architecture.as_deref())?;
    let id = info.id.context("Runner image has no immutable image ID")?;
    anyhow::ensure!(
        id.strip_prefix("sha256:").is_some_and(
            |digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        ),
        "Invalid runner image ID"
    );
    Ok((id, arch))
}

/// Refuse to execute a previously installed Linux listener built for another
/// architecture. The user can recreate the runner using the selected image.
pub fn verify_listener_arch(work_dir: &Path, arch: &str) -> Result<()> {
    use std::io::Read;
    let mut file = std::fs::File::open(work_dir.join("bin/Runner.Listener"))
        .context("Cannot inspect installed Linux runner listener")?;
    let mut header = [0u8; 20];
    file.read_exact(&mut header)?;
    anyhow::ensure!(
        &header[..4] == b"\x7fELF" && header[4] == 2 && header[5] == 1,
        "Expected a 64-bit little-endian Linux runner listener"
    );
    let machine = u16::from_le_bytes([header[18], header[19]]);
    let expected = match arch {
        "x64" => 62,
        "arm64" => 183,
        _ => anyhow::bail!("Unsupported runner architecture: {arch}"),
    };
    anyhow::ensure!(
        machine == expected,
        "Installed runner binary does not match the image architecture; recreate the runner"
    );
    Ok(())
}

async fn pull_image(docker: &Docker, image: &str) -> Result<()> {
    // Skip the pull if the image already exists locally (covers locally
    // built/tagged custom images that don't exist in any registry).
    match docker.inspect_image(image).await {
        Ok(_) => return Ok(()),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => {}
        Err(error) => return Err(error).context("Cannot inspect Docker image"),
    }

    let options = CreateImageOptionsBuilder::new().from_image(image).build();
    let mut stream = docker.create_image(Some(options), None, None);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    while let Some(next) = tokio::time::timeout_at(deadline, stream.next())
        .await
        .context("Docker image pull deadline exceeded")?
    {
        next.with_context(|| {
            format!("Failed to pull image '{image}'. For private registries, authenticate using Docker CLI and pre-pull the image on the engine used by HomeRun")
        })?;
    }
    docker
        .inspect_image(image)
        .await
        .with_context(|| format!("Cannot confirm image '{image}' after pull"))?;
    Ok(())
}

/// Each channel has independent backpressure and lifetime. Dropping one
/// reader cannot terminate the other channel or leave a silent follow task.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(super) struct LogHealth {
    pub channel: &'static str,
    pub connected: bool,
    /// Sticky for this process lifetime: reconnection cannot prove all
    /// historical telemetry was retained by the Docker log driver.
    pub gap_possible: bool,
    pub message: &'static str,
}

fn report_health(
    tx: &tokio::sync::watch::Sender<LogHealth>,
    connected: bool,
    gap: bool,
    message: &'static str,
) {
    tx.send_if_modified(|health| {
        let next = LogHealth {
            channel: health.channel,
            connected,
            gap_possible: health.gap_possible || gap,
            message,
        };
        if *health == next {
            false
        } else {
            *health = next;
            true
        }
    });
}

struct DockerLogReader {
    stream: tokio::io::DuplexStream,
    cancel: tokio_util::sync::CancellationToken,
    health: tokio::sync::watch::Receiver<LogHealth>,
}

impl AsyncRead for DockerLogReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl Drop for DockerLogReader {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Clone, Copy, Default)]
struct LogCursor {
    last: Option<chrono::DateTime<chrono::Utc>>,
    count: usize,
}

impl LogCursor {
    fn since(self) -> i32 {
        // The API takes seconds, not nanoseconds. Include the boundary
        // second again and suppress the already-delivered prefix.
        self.last
            .and_then(|time| i32::try_from(time.timestamp().saturating_sub(1)).ok())
            .unwrap_or(0)
            .max(0)
    }

    fn should_replay_skip(self, time: chrono::DateTime<chrono::Utc>, seen: &mut usize) -> bool {
        match self.last {
            Some(last) if time < last => true,
            Some(last) if time == last && *seen < self.count => {
                *seen += 1;
                true
            }
            _ => false,
        }
    }

    fn delivered(&mut self, time: chrono::DateTime<chrono::Utc>) {
        if self.last == Some(time) {
            self.count = self.count.saturating_add(1);
        } else {
            self.last = Some(time);
            self.count = 1;
        }
    }
}

fn timestamped_log_frame(message: &[u8]) -> Result<(chrono::DateTime<chrono::Utc>, &[u8])> {
    let split = message
        .iter()
        .take(64)
        .position(|byte| *byte == b' ')
        .context("Docker log frame has no timestamp separator")?;
    let timestamp = std::str::from_utf8(&message[..split])?;
    let time = chrono::DateTime::parse_from_rfc3339(timestamp)?.with_timezone(&chrono::Utc);
    Ok((time, &message[split + 1..]))
}

fn next_log_retry(delay: Duration) -> Duration {
    (delay * 2).min(Duration::from_secs(30))
}

fn spawn_log_channel(docker: Docker, container_id: String, stdout: bool) -> DockerLogReader {
    let (reader, mut writer) = duplex(64 * 1024);
    let cancel = tokio_util::sync::CancellationToken::new();
    let task_cancel = cancel.clone();
    let channel = if stdout { "stdout" } else { "stderr" };
    let (health_tx, health) = tokio::sync::watch::channel(LogHealth {
        channel,
        connected: false,
        gap_possible: false,
        message: "Connecting Docker log stream",
    });
    tokio::spawn(async move {
        let mut cursor = LogCursor::default();
        let mut retry = Duration::from_secs(1);
        loop {
            let replay = cursor;
            let mut seen = 0usize;
            let mut replaying = replay.last.is_some();
            let options = LogsOptionsBuilder::new()
                .follow(true)
                .stdout(stdout)
                .stderr(!stdout)
                .timestamps(true)
                .since(replay.since())
                .build();
            let mut stream = docker.logs(&container_id, Some(options));
            let clean_end = loop {
                let frame = tokio::select! {
                    _ = task_cancel.cancelled() => return,
                    frame = stream.next() => frame,
                };
                let message = match frame {
                    Some(Ok(LogOutput::StdOut { message })) if stdout => message,
                    Some(Ok(LogOutput::StdErr { message })) if !stdout => message,
                    Some(Ok(_)) => {
                        report_health(&health_tx, false, true, "Unexpected Docker log channel");
                        tracing::warn!(container = %container_id, channel, "Unexpected Docker log channel; telemetry may be incomplete");
                        continue;
                    }
                    Some(Err(error)) => {
                        report_health(
                            &health_tx,
                            false,
                            true,
                            "Docker log stream interrupted; reconnecting",
                        );
                        tracing::warn!(container = %container_id, channel, %error, "Docker log stream interrupted; retrying");
                        break false;
                    }
                    None => break true,
                };
                let (time, payload) = match timestamped_log_frame(&message) {
                    Ok(frame) => frame,
                    Err(error) => {
                        report_health(
                            &health_tx,
                            false,
                            true,
                            "Malformed Docker log timestamp; frame omitted",
                        );
                        tracing::error!(container = %container_id, channel, %error, "Cannot safely resume Docker log stream; frame omitted");
                        continue;
                    }
                };
                if replaying {
                    if replay.should_replay_skip(time, &mut seen) {
                        continue;
                    }
                    if seen < replay.count {
                        report_health(
                            &health_tx,
                            false,
                            true,
                            "Docker replay boundary missing; log rotation may have dropped records",
                        );
                    }
                    replaying = false;
                }
                if cursor.last.is_some_and(|last| time < last) {
                    // Once past the replay boundary, frames on this live
                    // connection are new even if the engine clock regresses.
                    report_health(
                        &health_tx,
                        true,
                        true,
                        "Docker log clock moved backwards; replay continuity uncertain",
                    );
                    tracing::warn!(container = %container_id, channel, "Docker log timestamps moved backwards");
                }
                let written = tokio::select! {
                    _ = task_cancel.cancelled() => return,
                    result = writer.write_all(payload) => result,
                };
                if written.is_err() {
                    return;
                }
                cursor.delivered(time);
                report_health(
                    &health_tx,
                    true,
                    false,
                    "Docker log stream receiving records",
                );
                retry = Duration::from_secs(1);
            };
            drop(stream);
            let inspected = tokio::select! {
                _ = task_cancel.cancelled() => return,
                result = tokio::time::timeout(
                    Duration::from_secs(10),
                    docker.inspect_container(&container_id, None),
                ) => result,
            };
            match inspected {
                Ok(Ok(container))
                    if clean_end
                        && container.state.as_ref().and_then(|state| state.running)
                            == Some(false) =>
                {
                    return
                }
                Ok(Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404,
                    ..
                })) => {
                    report_health(
                        &health_tx,
                        false,
                        true,
                        "Docker log source no longer exists",
                    );
                    tracing::warn!(container = %container_id, channel, "Docker log source no longer exists");
                    return;
                }
                Ok(Err(error)) => {
                    tracing::warn!(container = %container_id, channel, %error, "Cannot inspect Docker log source")
                }
                Err(error) => {
                    tracing::warn!(container = %container_id, channel, %error, "Docker log source inspection timed out")
                }
                _ => {}
            }
            report_health(
                &health_tx,
                false,
                true,
                "Docker telemetry unavailable; reconnect scheduled",
            );
            tracing::warn!(container = %container_id, channel, ?retry, "Docker telemetry unavailable; reconnect scheduled");
            tokio::select! {
                _ = task_cancel.cancelled() => return,
                _ = tokio::time::sleep(retry) => {}
            }
            retry = next_log_retry(retry);
        }
    });
    DockerLogReader {
        stream: reader,
        cancel,
        health,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_replay_skips_delivered_prefix_but_preserves_equal_timestamp_records() {
        let (first, payload) =
            timestamped_log_frame(b"2026-01-02T03:04:05.123456789Z first\n").unwrap();
        assert_eq!(payload, b"first\n");
        let (second, _) =
            timestamped_log_frame(b"2026-01-02T03:04:05.123456790Z second\n").unwrap();
        assert!(timestamped_log_frame(b"malformed frame\n").is_err());
        let mut cursor = LogCursor::default();
        cursor.delivered(first);
        cursor.delivered(first);
        let mut seen = 0;
        assert!(cursor.should_replay_skip(first, &mut seen));
        assert!(cursor.should_replay_skip(first, &mut seen));
        assert!(!cursor.should_replay_skip(first, &mut seen));
        assert!(!cursor.should_replay_skip(second, &mut seen));
        assert_eq!(cursor.since() as i64, first.timestamp() - 1);
    }

    #[tokio::test]
    async fn docker_log_stream_reconnects_without_replaying_delivered_records() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
            response::IntoResponse,
            Router,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tokio::io::AsyncReadExt;
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let app = Router::new().fallback(move |request: Request<Body>| {
            let observed = observed.clone();
            async move {
                if request.uri().path().ends_with("/logs") {
                    let attempt = observed.fetch_add(1, Ordering::SeqCst);
                    let first = docker_fixture_frame(1, b"2026-01-02T03:04:05.000000001Z first\n");
                    let second = docker_fixture_frame(1, b"2026-01-02T03:04:06.000000001Z second\n");
                    let frames = if attempt == 0 { first } else { [first, second].concat() };
                    return (StatusCode::OK, [("content-type","application/vnd.docker.raw-stream")], frames).into_response();
                }
                if request.uri().path().ends_with("/json") {
                    return axum::Json(serde_json::json!({"Id":"fixture","State":{"Running":observed.load(Ordering::SeqCst) < 2}})).into_response();
                }
                StatusCode::NOT_FOUND.into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let docker = Docker::connect_with_http(
            &format!("http://{address}"),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        let mut reader = spawn_log_channel(docker, "fixture".into(), true);
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(6), reader.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"first\nsecond\n");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(reader.health.borrow().gap_possible);
        server.abort();
    }

    #[test]
    fn log_retry_is_bounded() {
        let mut delay = Duration::from_secs(1);
        for _ in 0..20 {
            delay = next_log_retry(delay);
        }
        assert_eq!(delay, Duration::from_secs(30));
    }

    #[tokio::test]
    async fn dropping_one_log_reader_cancels_only_its_channel() {
        let (stdout, _stdout_writer) = duplex(64);
        let (stderr, _stderr_writer) = duplex(64);
        let out_cancel = tokio_util::sync::CancellationToken::new();
        let err_cancel = tokio_util::sync::CancellationToken::new();
        let (_tx, health) = tokio::sync::watch::channel(LogHealth {
            channel: "fixture",
            connected: false,
            gap_possible: false,
            message: "fixture",
        });
        let out = DockerLogReader {
            stream: stdout,
            cancel: out_cancel.clone(),
            health: health.clone(),
        };
        let err = DockerLogReader {
            stream: stderr,
            cancel: err_cancel.clone(),
            health,
        };
        drop(err);
        assert!(err_cancel.is_cancelled());
        assert!(!out_cancel.is_cancelled());
        drop(out);
        assert!(out_cancel.is_cancelled());
    }

    /// A `Docker` handle that constructs successfully (points at a real
    /// file, so `connect_with_unix`'s existence check passes) but fails
    /// every actual request — a regular file isn't a listening socket.
    /// Lets these tests assert "fails gracefully" without depending on a
    /// live Docker daemon being present on the test host.
    #[cfg(unix)]
    fn broken_docker_client() -> Docker {
        let path = std::env::temp_dir().join(format!(
            "homerun-test-not-a-socket-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, b"").unwrap();
        Docker::connect_with_unix(
            &format!("unix://{}", path.display()),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("constructing the client itself should succeed")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pull_image_does_not_treat_inspection_failure_as_missing_image() {
        let docker = broken_docker_client();
        let error = pull_image(&docker, "test-image:latest").await.unwrap_err();
        assert!(format!("{error:#}").contains("Cannot inspect Docker image"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_container_stats_fails_gracefully_without_daemon() {
        let docker = broken_docker_client();
        let result = container_stats(&docker, "nonexistent-container").await;
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_wait_container_fails_gracefully_without_daemon() {
        let docker = broken_docker_client();
        let result = wait_container(&docker, "nonexistent-container").await;
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_remove_container_reports_unreachable_daemon() {
        let docker = broken_docker_client();
        let result = remove_container(&docker, "nonexistent-container").await;
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_stop_container_reports_unreachable_daemon() {
        let docker = broken_docker_client();
        let result = stop_container(&docker, "nonexistent-container", Duration::from_secs(1)).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn pull_image_uses_local_image_or_confirms_pull_and_reports_private_registry() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
            response::IntoResponse,
            Router,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        // An isolated HTTP engine fixture, not the user's real Docker socket.
        for mode in 0..3 {
            let inspections = Arc::new(AtomicUsize::new(0));
            let pulls = Arc::new(AtomicUsize::new(0));
            let inspect = inspections.clone();
            let pull = pulls.clone();
            let app = Router::new().fallback(move |request: Request<Body>| {
                let inspect = inspect.clone();
                let pull = pull.clone();
                async move {
                    let path = request.uri().path();
                    if path.ends_with("/json") && path.contains("/images/") {
                        let count = inspect.fetch_add(1, Ordering::SeqCst);
                        if mode == 0 || (mode == 1 && count > 0) {
                            return (StatusCode::OK, [("content-type", "application/json")], r#"{"Id":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","Os":"linux","Architecture":"amd64"}"#).into_response();
                        }
                        return (StatusCode::NOT_FOUND, [("content-type", "application/json")], r#"{"message":"missing image"}"#).into_response();
                    }
                    if path.ends_with("/images/create") {
                        pull.fetch_add(1, Ordering::SeqCst);
                        if mode == 2 {
                            return (StatusCode::UNAUTHORIZED, [("content-type", "application/json")], r#"{"message":"authentication required"}"#).into_response();
                        }
                        return (StatusCode::OK, [("content-type", "application/json")], "{\"status\":\"Downloaded\"}\n").into_response();
                    }
                    (StatusCode::NOT_FOUND, "unexpected fixture request").into_response()
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let docker = Docker::connect_with_http(
                &format!("http://{address}"),
                5,
                bollard::API_DEFAULT_VERSION,
            )
            .unwrap();
            let result = pull_image(&docker, "fixture:latest").await;
            server.abort();
            match mode {
                0 => {
                    result.unwrap();
                    assert_eq!(pulls.load(Ordering::SeqCst), 0);
                }
                1 => {
                    result.unwrap();
                    assert_eq!(pulls.load(Ordering::SeqCst), 1);
                    assert_eq!(inspections.load(Ordering::SeqCst), 2);
                }
                _ => assert!(format!("{:#}", result.unwrap_err()).contains("pre-pull")),
            }
        }
    }

    #[test]
    fn container_errors_do_not_echo_secret_values() {
        let engine_error = bollard::errors::Error::DockerResponseServerError {
            status_code: 400,
            message: "API_TOKEN=synthetic-secret".into(),
        };
        let message = format!(
            "{:#}",
            safe_container_error("create", "runner", &engine_error)
        );
        assert!(message.contains("400"));
        assert!(!message.contains("synthetic-secret"));
    }

    #[tokio::test]
    async fn inspected_image_selects_explicit_platform_and_immutable_id_on_create() {
        use axum::{
            body::{to_bytes, Body},
            http::{Request, StatusCode},
            response::IntoResponse,
            Router,
        };
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        for (engine_arch, expected_arch, expected_platform) in [
            ("amd64", "x64", "linux%2Famd64"),
            ("arm64", "arm64", "linux%2Farm64"),
        ] {
            let created = Arc::new(AtomicBool::new(false));
            let observed = created.clone();
            let id = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let app = Router::new().fallback(move |request: Request<Body>| {
                let observed = observed.clone();
                async move {
                    let path = request.uri().path().to_owned();
                    let query = request.uri().query().unwrap_or("").to_owned();
                    if path.contains("/images/") && path.ends_with("/json") {
                        return axum::Json(
                            serde_json::json!({"Id":id,"Os":"linux","Architecture":engine_arch}),
                        )
                        .into_response();
                    }
                    if path.contains("/containers/") && path.ends_with("/json") {
                        return (
                            StatusCode::NOT_FOUND,
                            axum::Json(serde_json::json!({"message":"missing"})),
                        )
                            .into_response();
                    }
                    if path.ends_with("/containers/create") {
                        assert!(query.contains(expected_platform), "{query}");
                        let body = to_bytes(request.into_body(), 65536).await.unwrap();
                        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(body["Image"], id);
                        observed.store(true, Ordering::SeqCst);
                        return (
                            StatusCode::CREATED,
                            axum::Json(serde_json::json!({"Id":"fixture","Warnings":[]})),
                        )
                            .into_response();
                    }
                    if path.ends_with("/containers/fixture/start") {
                        return StatusCode::NO_CONTENT.into_response();
                    }
                    (StatusCode::NOT_FOUND, "unexpected fixture request").into_response()
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let docker = Docker::connect_with_http(
                &format!("http://{address}"),
                5,
                bollard::API_DEFAULT_VERSION,
            )
            .unwrap();
            let (resolved, arch) = resolve_runner_image(&docker, "fixture:latest")
                .await
                .unwrap();
            assert_eq!(resolved, id);
            assert_eq!(arch, expected_arch);
            let dir = tempfile::tempdir().unwrap();
            let result = create_and_start(
                &docker,
                dir.path(),
                &resolved,
                "fixture",
                vec![],
                vec!["true".into()],
            )
            .await;
            assert_eq!(result.unwrap(), "fixture");
            assert!(created.load(Ordering::SeqCst));
            server.abort();
        }
    }

    #[test]
    fn image_architecture_is_not_inferred_from_host() {
        assert_eq!(
            linux_runner_arch(Some("linux"), Some("amd64")).unwrap(),
            "x64"
        );
        assert_eq!(
            linux_runner_arch(Some("linux"), Some("arm64")).unwrap(),
            "arm64"
        );
        assert!(linux_runner_arch(Some("windows"), Some("amd64")).is_err());
        assert!(linux_runner_arch(Some("linux"), Some("386")).is_err());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        let mut header = [0u8; 20];
        header[..4].copy_from_slice(b"\x7fELF");
        header[4] = 2;
        header[5] = 1;
        header[18..20].copy_from_slice(&183u16.to_le_bytes());
        std::fs::write(dir.path().join("bin/Runner.Listener"), header).unwrap();
        assert!(verify_listener_arch(dir.path(), "arm64").is_ok());
        assert!(verify_listener_arch(dir.path(), "x64").is_err());
    }

    #[tokio::test]
    async fn legacy_secret_migration_is_retryable_and_never_overwrites_conflicting_credentials() {
        let store = crate::auth::keychain::ContainerSecretStore::default();
        let original = super::super::types::ContainerConfig {
            image: "fixture".into(),
            extra_env: vec![
                ("BUILD_TOKEN".into(), "synthetic-old".into()),
                ("MODE".into(), "test".into()),
            ],
            secret_env: vec![],
        };
        let migrated = migrate_legacy_environment("r1", &original, &store)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(migrated.extra_env, vec![("MODE".into(), "test".into())]);
        let reference = &migrated.secret_env[0].1;
        assert!(!serde_json::to_string(&migrated)
            .unwrap()
            .contains("synthetic-old"));
        assert_eq!(
            store.get(reference).await.unwrap().as_deref(),
            Some("synthetic-old")
        );
        assert_eq!(
            migrate_legacy_environment("r1", &original, &store)
                .await
                .unwrap(),
            Some(migrated.clone())
        );
        assert!(migrate_legacy_environment("r1", &migrated, &store)
            .await
            .unwrap()
            .is_none());
        store.put(reference, "rotated").await.unwrap();
        assert!(migrate_legacy_environment("r1", &original, &store)
            .await
            .is_err());
        assert_eq!(
            store.get(reference).await.unwrap().as_deref(),
            Some("rotated")
        );
        assert_eq!(original.extra_env[0].1, "synthetic-old");
    }

    #[test]
    fn registration_credential_is_never_in_runtime_environment() {
        let env = runtime_env(&[("EXAMPLE".into(), "value".into())]);
        assert_eq!(env, vec!["RUNNER_ALLOW_RUNASROOT=1", "EXAMPLE=value"]);
        for key in [
            "HOMERUN_RUNNER_TOKEN",
            "homerun_runner_url",
            "RUNNER_ALLOW_RUNASROOT",
            "bad=key",
        ] {
            assert!(validate_extra_env(&[(key.into(), "synthetic".into())]).is_err());
        }
        assert!(validate_extra_env(&[
            ("EXAMPLE".into(), "1".into()),
            ("example".into(), "2".into())
        ])
        .is_err());
    }

    #[tokio::test]
    async fn secret_references_resolve_without_serializing_values() {
        let store = crate::auth::keychain::ContainerSecretStore::default();
        let config = super::super::types::ContainerConfig {
            image: "image".into(),
            extra_env: vec![("MODE".into(), "test".into())],
            secret_env: vec![("API_TOKEN".into(), "fixture".into())],
        };
        assert!(resolve_container_environment(&config, &store)
            .await
            .is_err());
        store
            .put("fixture", "synthetic-private-value")
            .await
            .unwrap();
        let environment = resolve_container_environment(&config, &store)
            .await
            .unwrap();
        assert_eq!(
            environment[1],
            ("API_TOKEN".into(), "synthetic-private-value".into())
        );
        let serialized = serde_json::to_string(&config).unwrap();
        assert!(!serialized.contains("synthetic-private-value"));
        assert!(serialized.contains("fixture"));
        let mut duplicate = config.clone();
        duplicate.secret_env.push(("mode".into(), "fixture".into()));
        assert!(validate_container_environment(&duplicate).is_err());
        let mut legacy = config.clone();
        legacy
            .extra_env
            .push(("OLD_PASSWORD".into(), "synthetic".into()));
        assert!(validate_container_environment(&legacy).is_err());
        store.delete("fixture").await.unwrap();
        assert!(resolve_container_environment(&config, &store)
            .await
            .is_err());
    }

    fn docker_fixture_frame(channel: u8, data: &[u8]) -> Vec<u8> {
        let mut frame = vec![channel, 0, 0, 0];
        frame.extend_from_slice(&(data.len() as u32).to_be_bytes());
        frame.extend_from_slice(data);
        frame
    }

    #[tokio::test]
    async fn docker_registration_and_readiness_are_ordered_and_cleaned_up() {
        use axum::{
            body::{to_bytes, Body},
            http::{Request, StatusCode},
            response::IntoResponse,
            Router,
        };
        use std::sync::{Arc, Mutex};
        for scenario in 0..4 {
            let operations = Arc::new(Mutex::new(Vec::<String>::new()));
            let observed = operations.clone();
            let app = Router::new().fallback(move |request: Request<Body>| {
                let observed = observed.clone();
                async move {
                    let path = request.uri().path().to_owned();
                    let query = request.uri().query().unwrap_or("").to_owned();
                    let method = request.method().clone();
                    if path.contains("/images/") && path.ends_with("/json") {
                        return axum::Json(serde_json::json!({"Id":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","Os":"linux","Architecture":"amd64"})).into_response();
                    }
                    if path.ends_with("/containers/create") {
                        let registration = query.contains("homerun-configure-");
                        let body = to_bytes(request.into_body(), 65536).await.unwrap();
                        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let env = body["Env"].as_array().unwrap();
                        if registration {
                            assert!(env.iter().any(|value| value.as_str() == Some("HOMERUN_RUNNER_TOKEN=synthetic-registration")));
                        } else {
                            assert!(!env.iter().any(|value| value.as_str().unwrap_or("").contains("synthetic-registration")));
                            assert!(observed.lock().unwrap().iter().any(|op| op == "remove-helper"));
                        }
                        let id = if registration { "helper" } else { "runtime" };
                        observed.lock().unwrap().push(format!("create-{id}"));
                        return (StatusCode::CREATED, axum::Json(serde_json::json!({"Id":id,"Warnings":[]}))).into_response();
                    }
                    if path.ends_with("/containers/helper/start") || path.ends_with("/containers/runtime/start") {
                        observed.lock().unwrap().push(if path.contains("/helper/") {"start-helper".into()} else {"start-runtime".into()});
                        return StatusCode::NO_CONTENT.into_response();
                    }
                    if path.ends_with("/containers/helper/wait") {
                        observed.lock().unwrap().push("wait-helper".into());
                        return axum::Json(serde_json::json!({"StatusCode":if scenario == 1 {7} else {0}})).into_response();
                    }
                    if method == axum::http::Method::DELETE && (path.ends_with("/containers/helper") || path.ends_with("/containers/runtime")) {
                        observed.lock().unwrap().push(if path.ends_with("/helper") {"remove-helper".into()} else {"remove-runtime".into()});
                        return StatusCode::NO_CONTENT.into_response();
                    }
                    if path.ends_with("/containers/runtime/logs") {
                        observed.lock().unwrap().push("runtime-logs".into());
                        let data = if scenario == 2 {
                            docker_fixture_frame(1, b"registration failed\n")
                        } else {
                            [docker_fixture_frame(1, b"Listening for "), docker_fixture_frame(1, b"Jobs\n")].concat()
                        };
                        return (StatusCode::OK, [("content-type","application/vnd.docker.raw-stream")], data).into_response();
                    }
                    if path.ends_with("/containers/runtime/json") {
                        return axum::Json(serde_json::json!({"Id":"runtime","State":{"Running":scenario != 3}})).into_response();
                    }
                    (StatusCode::NOT_FOUND, axum::Json(serde_json::json!({"message":"missing"}))).into_response()
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let docker = Docker::connect_with_http(
                &format!("http://{address}"),
                5,
                bollard::API_DEFAULT_VERSION,
            )
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let result = configure_and_start_container(
                &docker,
                dir.path(),
                "fixture:latest",
                "https://github.com/o/r",
                "synthetic-registration",
                "fixture",
                &[],
                &[],
            )
            .await;
            if scenario == 0 {
                assert_eq!(result.unwrap().container_id, "runtime");
            } else {
                assert!(result.is_err());
            }
            let operations = operations.lock().unwrap();
            assert!(operations.starts_with(&[
                "create-helper".into(),
                "start-helper".into(),
                "wait-helper".into(),
                "remove-helper".into()
            ]));
            if scenario == 1 {
                assert!(!operations.iter().any(|op| op == "create-runtime"));
            } else if scenario != 0 {
                assert!(operations.iter().any(|op| op == "remove-runtime"));
            }
            server.abort();
        }
    }

    #[test]
    fn listening_readiness_requires_a_complete_runner_message() {
        assert!(listening_line("2026-03-23 07:54:51Z: Listening for Jobs"));
        assert!(listening_line("Listening for Jobs"));
        assert!(!listening_line("Not Listening for Jobs"));
        assert!(!listening_line("Listening for Jobs failed"));
    }

    #[test]
    fn test_compute_cpu_percent_one_full_core() {
        // One fully-busy core: the container used one core's worth of time
        // while the system advanced across all 4 cores (cpu_delta = interval,
        // system_delta = 4 * interval) → 100%.
        let pct = compute_cpu_percent(1_000, 0, 4_000, 0, 4);
        assert!((pct - 100.0).abs() < 1e-9, "got {pct}");
    }

    #[test]
    fn test_compute_cpu_percent_half_core_single_cpu() {
        // Half a core on a 1-CPU system: cpu_delta=50, system_delta=100 → 50%.
        let pct = compute_cpu_percent(150, 100, 200, 100, 1);
        assert!((pct - 50.0).abs() < 1e-9, "got {pct}");
    }

    #[test]
    fn test_compute_cpu_percent_zero_system_delta_is_zero() {
        // No system time elapsed (e.g. identical frames) → 0, not NaN/inf.
        let pct = compute_cpu_percent(1_000, 500, 5_000, 5_000, 4);
        assert_eq!(pct, 0.0);
    }

    #[test]
    fn test_compute_cpu_percent_counter_reset_saturates_to_zero() {
        // If the cumulative counters appear to go backwards (reset), the
        // saturating subtraction keeps the delta at 0 rather than underflowing.
        let pct = compute_cpu_percent(100, 200, 1_000, 2_000, 2);
        assert_eq!(pct, 0.0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_configure_and_start_container_fails_without_daemon() {
        let docker = broken_docker_client();
        let dir = tempfile::tempdir().unwrap();
        let result = configure_and_start_container(
            &docker,
            dir.path(),
            "ghcr.io/example/does-not-matter:latest",
            "https://github.com/test/repo",
            "fake-token",
            "test-runner",
            &["self-hosted".to_string()],
            &[],
        )
        .await;
        assert!(result.is_err());
    }

    /// `deregister` must surface Docker failures so callers retain the local
    /// runner and can retry instead of silently leaving a stale GitHub runner.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_deregister_fails_without_daemon() {
        let docker = broken_docker_client();
        let dir = tempfile::tempdir().unwrap();
        let result = deregister(
            &docker,
            dir.path(),
            "ghcr.io/example/does-not-matter:latest",
            "fake-token",
        )
        .await;
        assert!(result.is_err());
    }
}
