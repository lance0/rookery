use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rookery_core::config::{BackendType, Config, Profile};
use rookery_core::error::{Error, Result};
use rookery_core::state::ServerState;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::compose;
use crate::health;
use crate::logs::LogBuffer;
use crate::process::{ProcessInfo, ProcessManager};

/// Information about a running backend instance.
///
/// Captures the minimal set of fields needed for state persistence,
/// reconciliation on daemon restart, and status display.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendInfo {
    /// Process ID (set for llama-server, None for container-based backends).
    pub pid: Option<u32>,

    /// Docker container ID (set for vLLM, None for native process backends).
    #[serde(default)]
    pub container_id: Option<String>,

    /// Port the backend is listening on.
    pub port: u16,

    /// Profile name that was used to start this backend.
    pub profile: String,

    /// When the backend was started.
    pub started_at: DateTime<Utc>,

    /// Which backend type is running.
    pub backend_type: BackendType,

    /// Full command line used to start the backend.
    #[serde(default)]
    pub command_line: Vec<String>,

    /// Path to the executable (for llama-server process reconciliation).
    #[serde(default)]
    pub exe_path: Option<PathBuf>,

    /// `/proc/<pid>/stat` start time, identifying the process across PID reuse.
    #[serde(default)]
    pub start_ticks: Option<u64>,
}

/// Identifies which backend instance emitted a CUDA error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendErrorEvent {
    pub backend_type: BackendType,
    pub pid: Option<u32>,
    pub container_id: Option<String>,
}

/// The abstraction boundary between daemon orchestration and backend specifics.
///
/// Both `LlamaServerBackend` and `VllmBackend` implement this trait.
/// The daemon holds a single `Box<dyn InferenceBackend>` and calls these
/// methods without knowing which backend is active.
#[async_trait]
pub trait InferenceBackend: Send + Sync {
    /// Which backend implementation this is.
    ///
    /// The daemon compares this against the target profile's
    /// [`Profile::backend_type`](rookery_core::config::Profile::backend_type)
    /// before starting, so a start cannot silently reuse a resident backend
    /// built for a different engine.
    fn backend_type(&self) -> BackendType;

    /// Start the backend with the given config and profile name.
    ///
    /// Returns `BackendInfo` on success with all relevant metadata.
    async fn start(&self, config: &Config, profile: &str) -> Result<BackendInfo>;

    /// Stop the backend. No-op if not running.
    async fn stop(&self) -> Result<()>;

    /// Returns true if the backend is currently running.
    async fn is_running(&self) -> bool;

    /// Returns info about the running backend, or None if stopped.
    async fn process_info(&self) -> Option<BackendInfo>;

    /// Adopt an existing backend instance (used during daemon restart reconciliation).
    ///
    /// For llama-server: registers the PID for kill-by-PID on stop.
    /// For vLLM: registers the container ID for docker compose operations.
    async fn adopt(&self, info: BackendInfo) -> Result<()>;

    /// Convert the current backend state to a `ServerState` for persistence.
    async fn to_server_state(&self) -> ServerState;

    /// Returns true if the backend is in drain mode (swap in progress).
    fn is_draining(&self) -> bool;

    /// Set the drain mode flag (called by daemon during swap orchestration).
    fn set_draining(&self, draining: bool);
}

// ── Container startup supervision ─────────────────────────────────────────

/// How often a starting container is probed for liveness while its health
/// endpoint is polled.
const CONTAINER_LIVENESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Outcome of waiting for a containerized backend to answer its health endpoint.
#[derive(Debug)]
enum HealthWait {
    /// The endpoint answered successfully.
    Healthy,
    /// The health wait itself gave up.
    TimedOut(health::HealthError),
    /// The container disappeared while the endpoint was being polled.
    ContainerGone,
}

/// Wait for `port` to answer health while periodically confirming the container
/// that should be serving it is still alive.
///
/// A cold start that dies at load time (bad argv, missing weight, OOM) never
/// answers health, so without the liveness probe `start()` burns the full
/// multi-minute budget and then reports a timeout instead of the crash that
/// actually happened.
async fn wait_for_health_or_liveness<F, Fut>(
    port: u16,
    timeout: std::time::Duration,
    probe_interval: std::time::Duration,
    mut is_alive: F,
) -> HealthWait
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let health = health::wait_for_health(port, timeout);
    tokio::pin!(health);

    let mut ticker = tokio::time::interval(probe_interval);
    // `interval`'s first tick is immediate; swallow it so a container that has
    // only just been created is not mistaken for a dead one before Docker has
    // settled its state.
    ticker.tick().await;

    let mut consecutive_dead = 0u32;
    loop {
        tokio::select! {
            result = &mut health => {
                return match result {
                    Ok(()) => HealthWait::Healthy,
                    Err(e) => HealthWait::TimedOut(e),
                };
            }
            _ = ticker.tick() => {
                // The probe runs inside this arm, so the health future is not
                // polled meanwhile; bound it so a wedged Docker daemon cannot
                // outlast the health timeout. A timed-out probe is "unknown"
                // and treated as alive.
                let alive = tokio::time::timeout(probe_interval, is_alive())
                    .await
                    .unwrap_or(true);
                if alive {
                    consecutive_dead = 0;
                } else {
                    // The probes map any docker CLI error to "not running", so
                    // one miss may be a CLI hiccup; only a repeat ends a cold
                    // start that may be minutes into loading.
                    consecutive_dead += 1;
                    if consecutive_dead >= 2 {
                        return HealthWait::ContainerGone;
                    }
                }
            }
        }
    }
}

/// `docker <args>` captured as one string, for reporting a dying container's
/// output before it is removed. `None` when Docker cannot produce any.
async fn docker_log_tail(args: &[&str]) -> Option<String> {
    let out = tokio::process::Command::new("docker")
        .args(args)
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    // `docker logs` writes the container's stdout to our stdout and its stderr
    // to our stderr; startup failures are usually on the latter.
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Report a container's final log output before its container — and with it its
/// logs — is destroyed.
///
/// SGLang containers deliberately do not use `--rm` so a crash stays
/// diagnosable; a start() path that removes one must not take the evidence with
/// it silently.
fn report_log_tail(container: &str, reason: &str, tail: Option<String>, log_buffer: &LogBuffer) {
    match tail.filter(|t| !t.trim().is_empty()) {
        Some(text) => tracing::error!(
            container,
            reason,
            "removing container; last log output:\n{}",
            text.trim_end()
        ),
        None => {
            let buffered = log_buffer.last_n(40);
            if buffered.is_empty() {
                tracing::error!(
                    container,
                    reason,
                    "removing container; no log output was captured"
                );
            } else {
                tracing::error!(
                    container,
                    reason,
                    "removing container; last captured log output:\n{}",
                    buffered.join("\n")
                );
            }
        }
    }
}

// ── LlamaServerBackend ────────────────────────────────────────────────

/// Wraps the existing `ProcessManager` to implement `InferenceBackend`.
///
/// All trait methods delegate to `ProcessManager`, preserving existing behavior:
/// OOM protection, SIGTERM→SIGKILL timing, log capture, kill_on_drop(false),
/// and CUDA error detection.
pub struct LlamaServerBackend {
    process_manager: ProcessManager,
}

impl LlamaServerBackend {
    /// Create a new LlamaServerBackend with the given log buffer.
    pub fn new(log_buffer: Arc<LogBuffer>) -> Self {
        Self::new_with_error_notifier(log_buffer, None)
    }

    /// Create a backend that also forwards CUDA errors to a daemon-level watcher.
    pub fn new_with_error_notifier(
        log_buffer: Arc<LogBuffer>,
        daemon_error_tx: Option<watch::Sender<Option<BackendErrorEvent>>>,
    ) -> Self {
        Self {
            process_manager: ProcessManager::new_with_error_notifier(log_buffer, daemon_error_tx),
        }
    }

    /// Access the underlying ProcessManager (for daemon code that still needs it).
    pub fn process_manager(&self) -> &ProcessManager {
        &self.process_manager
    }
}

/// Convert a `ProcessInfo` (engine-internal) to a `BackendInfo` (trait-level).
fn process_info_to_backend_info(info: &ProcessInfo, backend_type: BackendType) -> BackendInfo {
    BackendInfo {
        pid: Some(info.pid),
        container_id: None,
        port: info.port,
        profile: info.profile.clone(),
        started_at: info.started_at,
        backend_type,
        command_line: info.command_line.clone(),
        exe_path: Some(info.exe_path.clone()),
        start_ticks: info.start_ticks,
    }
}

/// Convert a `BackendInfo` (trait-level) to a `ProcessInfo` (engine-internal).
///
/// Returns `Err` if `pid` is `None`, since LlamaServer backend requires a valid PID.
fn backend_info_to_process_info(info: &BackendInfo) -> Result<ProcessInfo> {
    let pid = info.pid.ok_or_else(|| {
        Error::ConfigValidation("pid required for LlamaServer BackendInfo".into())
    })?;
    Ok(ProcessInfo {
        pid,
        port: info.port,
        profile: info.profile.clone(),
        started_at: info.started_at,
        command_line: info.command_line.clone(),
        exe_path: info.exe_path.clone().unwrap_or_default(),
        start_ticks: info.start_ticks,
    })
}

#[async_trait]
impl InferenceBackend for LlamaServerBackend {
    fn backend_type(&self) -> BackendType {
        BackendType::LlamaServer
    }

    async fn start(&self, config: &Config, profile: &str) -> Result<BackendInfo> {
        let info = self.process_manager.start(config, profile).await?;
        Ok(process_info_to_backend_info(
            &info,
            BackendType::LlamaServer,
        ))
    }

    async fn stop(&self) -> Result<()> {
        self.process_manager.stop().await
    }

    async fn is_running(&self) -> bool {
        self.process_manager.is_running().await
    }

    async fn process_info(&self) -> Option<BackendInfo> {
        self.process_manager
            .process_info()
            .await
            .as_ref()
            .map(|i| process_info_to_backend_info(i, BackendType::LlamaServer))
    }

    async fn adopt(&self, info: BackendInfo) -> Result<()> {
        let process_info = backend_info_to_process_info(&info)?;
        self.process_manager.adopt(process_info).await;
        Ok(())
    }

    async fn to_server_state(&self) -> ServerState {
        self.process_manager.to_server_state().await
    }

    fn is_draining(&self) -> bool {
        self.process_manager.is_draining()
    }

    fn set_draining(&self, draining: bool) {
        self.process_manager.set_draining(draining);
    }
}

// ── CommandBackend ────────────────────────────────────────────────────

/// Runs a profile's `[command]` argv as a supervised local process.
///
/// Same `ProcessManager` as llama-server, so logs, CUDA-error detection,
/// SIGTERM-then-SIGKILL and adoption all behave identically. The difference is
/// readiness: `start()` waits for the profile's `health_path` for its own
/// `startup_timeout_secs`, because the daemon's 120 s post-start wait is sized
/// for llama-server and a multi-GB load routinely outlasts it.
pub struct CommandBackend {
    process_manager: ProcessManager,
}

impl CommandBackend {
    pub fn new_with_error_notifier(
        log_buffer: Arc<LogBuffer>,
        daemon_error_tx: Option<watch::Sender<Option<BackendErrorEvent>>>,
    ) -> Self {
        Self {
            process_manager: ProcessManager::new_with_error_notifier(log_buffer, daemon_error_tx)
                .with_backend_type(BackendType::Command),
        }
    }
}

#[async_trait]
impl InferenceBackend for CommandBackend {
    fn backend_type(&self) -> BackendType {
        BackendType::Command
    }

    async fn start(&self, config: &Config, profile: &str) -> Result<BackendInfo> {
        let prof = config
            .profiles
            .get(profile)
            .ok_or_else(|| Error::ProfileNotFound(profile.into()))?;
        let cmd = prof.command.as_ref().ok_or_else(|| {
            Error::ConfigValidation(format!("profile '{profile}' has no command sub-table"))
        })?;
        let timeout = std::time::Duration::from_secs(cmd.startup_timeout_secs);

        self.process_manager.start(config, profile).await?;

        // Fail as soon as the process dies rather than polling a dead port for
        // the whole startup timeout.
        let exited = async {
            while self.process_manager.is_running().await {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        };
        let failure = tokio::select! {
            r = health::wait_for_health_at(prof.port, &cmd.health_path, timeout) => r.err().map(|e| e.to_string()),
            () = exited => Some("process exited before becoming healthy".to_string()),
        };
        if let Some(e) = failure {
            let _ = self.process_manager.stop().await;
            return Err(Error::ConfigValidation(format!(
                "command backend for profile '{profile}' did not become healthy on {}: {e}",
                cmd.health_path
            )));
        }

        self.process_manager.refresh_exe_path().await;
        self.process_info()
            .await
            .ok_or_else(|| Error::Io(std::io::Error::other("process info missing after start")))
    }

    async fn stop(&self) -> Result<()> {
        self.process_manager.stop().await
    }

    async fn is_running(&self) -> bool {
        self.process_manager.is_running().await
    }

    async fn process_info(&self) -> Option<BackendInfo> {
        self.process_manager
            .process_info()
            .await
            .as_ref()
            .map(|i| process_info_to_backend_info(i, BackendType::Command))
    }

    async fn adopt(&self, info: BackendInfo) -> Result<()> {
        let process_info = backend_info_to_process_info(&info)?;
        self.process_manager.adopt(process_info).await;
        Ok(())
    }

    async fn to_server_state(&self) -> ServerState {
        self.process_manager.to_server_state().await
    }

    fn is_draining(&self) -> bool {
        self.process_manager.is_draining()
    }

    fn set_draining(&self, draining: bool) {
        self.process_manager.set_draining(draining);
    }
}

// ── VllmBackend ───────────────────────────────────────────────────────

/// How long to wait for a vLLM container to answer `/health` after `up -d`.
///
/// **Deliberately not shared with the llama-server path**, which stays at the
/// 120s used by `app_state.rs` and `routes.rs`. llama-server mmaps a local
/// GGUF and is serving in seconds; a vLLM cold start has to download weights,
/// load them, run `torch.compile` and capture CUDA graphs — routinely 3-5 min
/// for a 27B (the reference compose uses `start_period: 300s`).
///
/// Do NOT "unify" these: raising the llama-server timeout lengthens the
/// worst-case `op_lock` hold during a swap, which already runs against
/// `TimeoutStopSec=90` (LAN-1074).
const VLLM_HEALTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Manages a vLLM inference backend via Docker Compose.
///
/// Lifecycle:
/// - `start()`: writes compose file via `generate_compose()`, runs `docker compose up -d`,
///   polls health endpoint, captures container ID.
/// - `stop()`: runs `docker compose down`, clears internal state.
/// - `is_running()`: checks container status via `docker compose ps`, not /proc PID.
/// - `adopt()`: accepts BackendInfo with container_id, verifies container is running.
pub struct VllmBackend {
    /// Path to the generated docker-compose.yml file.
    compose_file_path: PathBuf,
    /// Container ID of the running vLLM container.
    container_id: Mutex<Option<String>>,
    /// Shared log buffer for streaming log output.
    log_buffer: Arc<LogBuffer>,
    /// Drain flag managed by daemon-level swap orchestration.
    draining: AtomicBool,
    /// Optional daemon-level CUDA error notifier that survives backend swaps.
    daemon_error_tx: Option<watch::Sender<Option<BackendErrorEvent>>>,
    /// Info about the running backend (profile, port, started_at, etc.).
    info: Mutex<Option<BackendInfo>>,
    /// Handle to the background log capture task (docker compose logs -f).
    /// Aborted on stop() to terminate log streaming.
    log_task: Mutex<Option<JoinHandle<()>>>,
    /// Set before `docker compose up -d` and cleared by a successful stop(), so
    /// stop() runs `down` even when the start never learned a container id
    /// (it failed or was abandoned between `up` and capturing the id).
    up_issued: AtomicBool,
}

impl VllmBackend {
    /// Create a new VllmBackend.
    ///
    /// `compose_file_path` is the path where the generated docker-compose.yml will be written.
    pub fn new(compose_file_path: PathBuf, log_buffer: Arc<LogBuffer>) -> Self {
        Self::new_with_error_notifier(compose_file_path, log_buffer, None)
    }

    /// Create a backend that also forwards CUDA errors to a daemon-level watcher.
    pub fn new_with_error_notifier(
        compose_file_path: PathBuf,
        log_buffer: Arc<LogBuffer>,
        daemon_error_tx: Option<watch::Sender<Option<BackendErrorEvent>>>,
    ) -> Self {
        Self {
            compose_file_path,
            container_id: Mutex::new(None),
            log_buffer,
            draining: AtomicBool::new(false),
            daemon_error_tx,
            info: Mutex::new(None),
            log_task: Mutex::new(None),
            up_issued: AtomicBool::new(false),
        }
    }

    /// Check if Docker is available by running `docker compose version`.
    /// Returns a user-friendly error if Docker is not available.
    async fn check_docker_available() -> Result<()> {
        match tokio::process::Command::new("docker")
            .args(["compose", "version"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
        {
            Ok(status) if status.success() => Ok(()),
            Ok(_) => Err(Error::ConfigValidation(
                "Docker Compose is not available. Install Docker with the Compose plugin to use vLLM profiles.".into(),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::ConfigValidation(
                "Docker is not installed. Install Docker with the Compose plugin to use vLLM profiles.".into(),
            )),
            Err(_) => Err(Error::ConfigValidation(
                "Docker is not available. Ensure the Docker daemon is running to use vLLM profiles.".into(),
            )),
        }
    }

    /// Run a docker compose command with the compose file path.
    /// Returns stdout on success, or a user-friendly error.
    async fn docker_compose_cmd(&self, args: &[&str]) -> Result<String> {
        let output = tokio::process::Command::new("docker")
            .arg("compose")
            .arg("-f")
            .arg(&self.compose_file_path)
            .args(args)
            .output()
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Error::ConfigValidation(
                        "Docker is not installed. Install Docker with the Compose plugin to use vLLM profiles.".into(),
                    )
                } else {
                    Error::ConfigValidation(format!(
                        "Failed to run Docker Compose: {}",
                        user_friendly_io_error(&e)
                    ))
                }
            })?;

        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(Error::ConfigValidation(format!(
                "Docker Compose command failed: {}",
                sanitize_docker_error(&stderr)
            )))
        }
    }

    /// Check if the container managed by this compose file is running.
    async fn is_container_running(&self) -> bool {
        match self.docker_compose_cmd(&["ps", "-q"]).await {
            Ok(output) => !output.trim().is_empty(),
            Err(_) => false,
        }
    }

    /// Capture the container ID from `docker compose ps -q`.
    async fn capture_container_id(&self) -> Result<String> {
        let output = self.docker_compose_cmd(&["ps", "-q"]).await?;
        let id = output.trim().to_string();
        if id.is_empty() {
            return Err(Error::ConfigValidation(
                "vLLM container started but no container ID returned".into(),
            ));
        }
        Ok(id)
    }

    /// Tail of the compose project's logs, for the start-failure error path.
    async fn compose_log_tail(&self, lines: usize) -> Option<String> {
        let path = self.compose_file_path.to_str()?;
        let tail = lines.to_string();
        docker_log_tail(&["compose", "-f", path, "logs", "--no-color", "--tail", &tail]).await
    }

    /// Spawn a background task that captures logs from `docker compose logs -f --no-color`
    /// and pipes each line into the shared LogBuffer with a `[vllm]` prefix.
    ///
    /// The task also watches for CUDA errors in the log stream and triggers
    /// the CUDA error watch channel when detected.
    ///
    /// The task handles the docker compose process ending (container stops)
    /// gracefully without panicking.
    async fn spawn_log_capture(&self, container_id: String) {
        let compose_path = self.compose_file_path.clone();
        let log_buffer = self.log_buffer.clone();
        let daemon_error_tx = self.daemon_error_tx.clone();

        let handle = tokio::spawn(async move {
            let child_result = tokio::process::Command::new("docker")
                .arg("compose")
                .arg("-f")
                .arg(&compose_path)
                .args(["logs", "-f", "--no-color"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn();

            let mut child = match child_result {
                Ok(child) => child,
                Err(e) => {
                    tracing::warn!(error = %e, "failed to spawn docker compose logs");
                    return;
                }
            };

            let stdout = match child.stdout.take() {
                Some(stdout) => stdout,
                None => {
                    tracing::warn!("docker compose logs produced no stdout");
                    return;
                }
            };

            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();

            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        // Check for CUDA errors before pushing to log buffer
                        if is_cuda_error(&line) {
                            tracing::error!("CUDA error detected in vLLM logs: {line}");
                            if let Some(tx) = &daemon_error_tx {
                                let _ = tx.send(Some(BackendErrorEvent {
                                    backend_type: BackendType::Vllm,
                                    pid: None,
                                    container_id: Some(container_id.clone()),
                                }));
                            }
                        }
                        log_buffer.push(format!("[vllm] {line}"));
                    }
                    Ok(None) => {
                        // Stream ended — container stopped or docker compose exited
                        tracing::info!("vLLM log capture stream ended (container stopped)");
                        break;
                    }
                    Err(e) => {
                        // I/O error reading from the stream — log and exit gracefully
                        tracing::warn!(error = %e, "error reading vLLM log stream");
                        break;
                    }
                }
            }

            // Wait for the docker compose logs process to exit to avoid zombies
            let _ = child.wait().await;
        });

        // Abort any handle we displace — a second start()/adopt() without an
        // intervening stop() would otherwise leak a `docker compose logs -f`
        // child that keeps tailing and double-reports CUDA errors.
        if let Some(old) = self.log_task.lock().await.replace(handle) {
            old.abort();
        }
    }
}

/// Detect CUDA errors in a log line.
///
/// Triggers on lines containing "CUDA error" or "cuda out of memory" (case-insensitive).
/// Does NOT trigger on normal CUDA informational lines like "Using CUDA device 0".
fn is_cuda_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("cuda error") || lower.contains("cuda out of memory")
}

#[async_trait]
impl InferenceBackend for VllmBackend {
    fn backend_type(&self) -> BackendType {
        BackendType::Vllm
    }

    async fn start(&self, config: &Config, profile: &str) -> Result<BackendInfo> {
        // Generate the compose file FIRST — config-related failures should
        // happen before any Docker commands are executed
        let yaml = compose::generate_compose(config, profile)?;

        // Now check Docker availability
        Self::check_docker_available().await?;

        // Write the generated compose file
        if let Some(parent) = self.compose_file_path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(Error::Io)?;
        }
        tokio::fs::write(&self.compose_file_path, &yaml)
            .await
            .map_err(Error::Io)?;

        tracing::info!(profile, compose_file = %self.compose_file_path.display(), "starting vLLM via docker compose");

        // Run docker compose up -d
        self.up_issued.store(true, Ordering::SeqCst);
        self.docker_compose_cmd(&["up", "-d"]).await?;

        // Capture container ID
        let cid = self.capture_container_id().await?;
        tracing::info!(container_id = %cid, "vLLM container started");

        let prof = config
            .profiles
            .get(profile)
            .ok_or_else(|| Error::ProfileNotFound(profile.into()))?;

        let started_at = Utc::now();

        // Build the command line from compose generation (for display/persistence)
        let command_line = config
            .resolve_command_line(profile)
            .unwrap_or_else(|_| vec![]);

        let backend_info = BackendInfo {
            start_ticks: None,
            pid: None,
            container_id: Some(cid.clone()),
            port: prof.port,
            profile: profile.to_string(),
            started_at,
            backend_type: BackendType::Vllm,
            command_line,
            exe_path: None,
        };

        *self.container_id.lock().await = Some(cid.clone());
        *self.info.lock().await = Some(backend_info.clone());

        // Poll health endpoint with exponential backoff, on the vLLM cold-start
        // budget rather than llama-server's. The container is probed alongside:
        // one that exited at load time (missing weight, bad argv, OOM) never
        // answers, and waiting out the full budget would report a timeout
        // instead of the crash that actually happened.
        match wait_for_health_or_liveness(
            prof.port,
            VLLM_HEALTH_TIMEOUT,
            CONTAINER_LIVENESS_INTERVAL,
            || self.is_container_running(),
        )
        .await
        {
            HealthWait::Healthy => {
                tracing::info!(profile, port = prof.port, "vLLM health check passed");
            }
            outcome => {
                let (reason, detail) = match &outcome {
                    HealthWait::ContainerGone => (
                        "container exited during startup",
                        format!("vLLM container '{cid}' exited before it became healthy"),
                    ),
                    HealthWait::TimedOut(e) => (
                        "health check timed out",
                        format!(
                            "vLLM container did not become healthy within {VLLM_HEALTH_TIMEOUT:?} \
                             (weight download and CUDA graph capture can be slow on a cold cache): {e}"
                        ),
                    ),
                    HealthWait::Healthy => unreachable!("healthy branch handled above"),
                };
                tracing::error!(container_id = %cid, reason, "vLLM start failed, cleaning up");
                let tail = self.compose_log_tail(60).await;
                report_log_tail(&cid, reason, tail, &self.log_buffer);

                // `container_id` is the only handle `stop()` has. Clear it only
                // once the teardown provably succeeded — otherwise a later stop
                // reports success while the container still holds the GPU — and
                // return the original health error either way.
                match self.docker_compose_cmd(&["down"]).await {
                    Ok(_) => {
                        *self.container_id.lock().await = None;
                        *self.info.lock().await = None;
                        self.up_issued.store(false, Ordering::SeqCst);
                    }
                    Err(down_err) => {
                        tracing::error!(
                            container_id = %cid,
                            error = %down_err,
                            "failed to remove the unhealthy vLLM container; keeping its \
                             identity so stop() can retry"
                        );
                    }
                }
                return Err(Error::ConfigValidation(detail));
            }
        }

        // Spawn log capture task after successful start
        self.spawn_log_capture(cid).await;

        Ok(backend_info)
    }

    async fn stop(&self) -> Result<()> {
        // No-op if nothing was ever brought up
        let has_container = self.container_id.lock().await.is_some();
        if !has_container && !self.up_issued.load(Ordering::SeqCst) {
            return Ok(());
        }

        tracing::info!("stopping vLLM via docker compose down");

        // Propagate docker compose down errors — do NOT clear state if the
        // container might still be running.
        self.docker_compose_cmd(&["down"]).await?;

        // Only tear down log capture once the container is provably gone.
        // Aborting first meant a transient `down` failure left a container
        // still serving with no log stream, so `is_cuda_error` never saw
        // another line and the CUDA-error channel was dead for its lifetime.
        if let Some(handle) = self.log_task.lock().await.take() {
            handle.abort();
        }

        // Only clear internal state after successful docker compose down
        *self.container_id.lock().await = None;
        *self.info.lock().await = None;
        self.up_issued.store(false, Ordering::SeqCst);

        Ok(())
    }

    async fn is_running(&self) -> bool {
        // Must use container checks, NOT /proc PID checks
        let has_container = self.container_id.lock().await.is_some();
        if !has_container {
            return false;
        }
        self.is_container_running().await
    }

    async fn process_info(&self) -> Option<BackendInfo> {
        self.info.lock().await.clone()
    }

    async fn adopt(&self, info: BackendInfo) -> Result<()> {
        let cid = info.container_id.clone().ok_or_else(|| {
            Error::ConfigValidation("container_id required for VllmBackend adopt".into())
        })?;

        tracing::info!(container_id = %cid, profile = %info.profile, "adopting existing vLLM container");

        // Verify the container is actually running AND matches the expected container ID.
        // `docker compose ps -q` returns container IDs for running services.
        // We must confirm the returned ID matches the BackendInfo.container_id.
        let running_id = match self.docker_compose_cmd(&["ps", "-q"]).await {
            Ok(output) => {
                let id = output.trim().to_string();
                if id.is_empty() {
                    return Err(Error::ConfigValidation(format!(
                        "cannot adopt vLLM container '{cid}': no container is running"
                    )));
                }
                id
            }
            Err(_) => {
                return Err(Error::ConfigValidation(format!(
                    "cannot adopt vLLM container '{cid}': container is not running"
                )));
            }
        };

        // Verify the running container ID matches the expected one.
        // Docker may return full 64-char IDs while BackendInfo stores a 12-char short ID
        // (or vice versa), so compare using a prefix match.
        if !running_id.starts_with(cid.as_str()) && !cid.starts_with(running_id.as_str()) {
            return Err(Error::ConfigValidation(format!(
                "cannot adopt vLLM container '{cid}': running container ID '{running_id}' does not match"
            )));
        }

        *self.container_id.lock().await = Some(cid.clone());
        *self.info.lock().await = Some(info);

        // Resume log capture for the adopted container
        self.spawn_log_capture(cid).await;

        Ok(())
    }

    async fn to_server_state(&self) -> ServerState {
        let container_running = self.is_running().await;
        let info = self.info.lock().await.clone();

        match (container_running, info) {
            (true, Some(info)) => ServerState::Running {
                start_ticks: None,
                profile: info.profile,
                pid: 0, // No PID for container-based backends
                port: info.port,
                since: info.started_at,
                command_line: info.command_line,
                exe_path: None,
                backend_type: BackendType::Vllm,
                container_id: info.container_id,
            },
            _ => ServerState::Stopped,
        }
    }

    fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    fn set_draining(&self, draining: bool) {
        self.draining.store(draining, Ordering::SeqCst);
    }
}

/// Convert raw Docker error output to a user-friendly message.
fn sanitize_docker_error(stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        return "unknown error".to_string();
    }
    // Take the first meaningful line, strip ANSI codes
    trimmed
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

/// Convert an I/O error to a user-friendly message (no raw stderr).
fn user_friendly_io_error(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "command not found".to_string(),
        std::io::ErrorKind::PermissionDenied => "permission denied".to_string(),
        _ => e.to_string(),
    }
}

// ── SGLang backend ───────────────────────────────────────────────────

/// SGLang cold start is weight load + CUDA graph capture. Measured 60-90 s on a
/// 5090 with a 20 GB NVFP4 checkpoint and a DFlash2 drafter; the budget is
/// deliberately well above that and must NOT inherit llama-server's, which is
/// tuned for an mmap'd local binary.
const SGLANG_HEALTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// How long `start()` waits for `docker run` to produce a container.
///
/// A first run pulls the image inside this window (multi-GB, cold network), so
/// this is a pull budget, not a container-creation budget. The `docker run`
/// client exiting is the fast failure signal; the bound only covers a client
/// that is wedged rather than working.
const SGLANG_CONTAINER_APPEAR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);

/// Docker-based SGLang backend, driven by plain `docker run` rather than compose.
///
/// Unlike [`VllmBackend`] there is no compose file: the container is fully
/// described by the `[profiles.<name>.sglang]` sub-table, and the argv is built
/// as a `Vec<String>` and handed straight to `docker`. That is load-bearing, not
/// stylistic — `--json-model-override-args {"language_model_only":true}` must
/// reach the process as ONE argv element with its inner double quotes intact.
/// Routing it through a shell strips them and SGLang dies in `json.loads`.
pub struct SglangBackend {
    /// Container name we reserve, derived from the profile.
    container_name: Mutex<Option<String>>,
    container_id: Mutex<Option<String>>,
    log_buffer: Arc<LogBuffer>,
    draining: AtomicBool,
    daemon_error_tx: Option<watch::Sender<Option<BackendErrorEvent>>>,
    info: Mutex<Option<BackendInfo>>,
    log_task: Mutex<Option<JoinHandle<()>>>,
    /// Supervisor for the detached `docker run` client.
    ///
    /// `docker run` without `-d` stays attached for the container's lifetime;
    /// the client is only needed to reap it and to make a failed first run
    /// abortable. Kept here so the poll-failure and stop paths can end it
    /// instead of leaking a process (and, with `kill_on_drop(true)`, its child).
    run_task: Mutex<Option<JoinHandle<()>>>,
}

impl SglangBackend {
    pub fn new(log_buffer: Arc<LogBuffer>) -> Self {
        Self::new_with_error_notifier(log_buffer, None)
    }

    pub fn new_with_error_notifier(
        log_buffer: Arc<LogBuffer>,
        daemon_error_tx: Option<watch::Sender<Option<BackendErrorEvent>>>,
    ) -> Self {
        Self {
            container_name: Mutex::new(None),
            container_id: Mutex::new(None),
            log_buffer,
            draining: AtomicBool::new(false),
            daemon_error_tx,
            info: Mutex::new(None),
            log_task: Mutex::new(None),
            run_task: Mutex::new(None),
        }
    }

    /// `docker version` — we need the engine, not the compose plugin.
    async fn check_docker_available() -> Result<()> {
        match tokio::process::Command::new("docker")
            .args(["version", "--format", "{{.Server.Version}}"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
        {
            Ok(status) if status.success() => Ok(()),
            Ok(_) => Err(Error::ConfigValidation(
                "The Docker daemon is not responding. Start it to use SGLang profiles.".into(),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::ConfigValidation(
                "Docker is not installed. Install Docker to use SGLang profiles.".into(),
            )),
            Err(_) => Err(Error::ConfigValidation(
                "Docker is not available. Ensure the Docker daemon is running to use SGLang profiles.".into(),
            )),
        }
    }

    fn container_name_for(profile: &str) -> String {
        format!("rookery-sglang-{profile}")
    }

    /// Remove any stale container holding our name.
    ///
    /// The daemon can hold a name reservation for an already-exited container,
    /// where `docker run` fails on the name while `inspect`/`rm` both report
    /// "no such container". Best-effort: failures here are not fatal.
    async fn remove_stale_container(name: &str) {
        let _ = Self::remove_container(name).await;
    }

    /// `docker rm -f` the named container, treating "already gone" as success.
    ///
    /// Unlike [`Self::remove_stale_container`], the caller gets the failure so a
    /// start() cleanup path can keep the identity when the container survives.
    async fn remove_container(name: &str) -> Result<()> {
        let out = tokio::process::Command::new("docker")
            .args(["rm", "-f", name])
            .output()
            .await
            .map_err(Error::Io)?;

        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("no such container") || lower.contains("is not running") {
            return Ok(());
        }
        Err(Error::ConfigValidation(format!(
            "failed to remove SGLang container '{name}': {}",
            sanitize_docker_error(&stderr)
        )))
    }

    /// Last `lines` lines of the named container's output, for error reporting.
    async fn container_log_tail(name: &str, lines: usize) -> Option<String> {
        let tail = lines.to_string();
        docker_log_tail(&["logs", "--tail", &tail, name]).await
    }

    async fn is_container_running_named(name: &str) -> bool {
        match tokio::process::Command::new("docker")
            .args(["inspect", "--format", "{{.State.Running}}", name])
            .output()
            .await
        {
            Ok(out) if out.status.success() => {
                String::from_utf8_lossy(&out.stdout).trim() == "true"
            }
            _ => false,
        }
    }

    async fn container_id_for(name: &str) -> Result<String> {
        let out = tokio::process::Command::new("docker")
            .args(["inspect", "--format", "{{.Id}}", name])
            .output()
            .await
            .map_err(Error::Io)?;
        if !out.status.success() {
            return Err(Error::ConfigValidation(format!(
                "SGLang container '{name}' started but its ID could not be read: {}",
                sanitize_docker_error(&String::from_utf8_lossy(&out.stderr))
            )));
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if id.is_empty() {
            return Err(Error::ConfigValidation(
                "SGLang container started but no container ID returned".into(),
            ));
        }
        Ok(id)
    }

    /// Build the full `docker run` argv.
    ///
    /// Returned as a `Vec<String>` and never joined into a shell string — see
    /// the type-level note on [`SglangBackend`].
    pub fn build_docker_argv(profile_name: &str, prof: &Profile) -> Result<Vec<String>> {
        let cfg = prof.sglang.as_ref().ok_or_else(|| {
            Error::ConfigValidation(format!(
                "profile '{profile_name}' has no [profiles.{profile_name}.sglang] sub-table"
            ))
        })?;

        // Resolve the host HF cache: explicit config, else $HF_HOME, else the
        // standard ~/.cache/huggingface.
        let hf_cache = cfg
            .hf_cache
            .clone()
            .or_else(|| std::env::var("HF_HOME").ok())
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| format!("{h}/.cache/huggingface"))
            })
            .ok_or_else(|| {
                Error::ConfigValidation(
                    "cannot resolve the HuggingFace cache: set hf_cache in the sglang \
                     sub-table, or export HF_HOME"
                        .into(),
                )
            })?;

        let name = Self::container_name_for(profile_name);
        let port = prof.port.to_string();
        // Deliberately NOT --rm. Cleanup is already handled by
        // remove_stale_container(), which runs immediately before every `docker run`
        // and again on stop, so --rm buys nothing -- while costing the one thing you
        // need after a crash. It deletes the dead container, and its logs with it, the
        // instant it exits. On 2026-09-04 SGLang exited 0 after 15.7h under live use;
        // the canary restarted it correctly, but the container was already destroyed
        // and there was nothing left to diagnose from. Leave the corpse for the next
        // start to bury.
        let mut a: Vec<String> = vec![
            "run".into(),
            "--name".into(),
            name,
            "--device".into(),
            "nvidia.com/gpu=all".into(),
            format!("--shm-size={}", cfg.shm_size),
            "--ipc=host".into(),
            "-v".into(),
            format!("{hf_cache}:/hf"),
            "-e".into(),
            "HF_HOME=/hf".into(),
            "-e".into(),
            "HF_HUB_OFFLINE=1".into(),
            "-e".into(),
            "PYTORCH_CUDA_ALLOC_CONF=expandable_segments:True".into(),
        ];

        // Off unless the operator overrides it. Enabling it re-sizes the KV pool
        // from memory measured AFTER cuda-graph capture, when almost nothing is
        // left: measured 137,735 -> 1,560 usable tokens.
        if !cfg.env.contains_key("SGLANG_ENABLE_POST_CAPTURE_KV_SIZING") {
            a.push("-e".into());
            a.push("SGLANG_ENABLE_POST_CAPTURE_KV_SIZING=0".into());
        }
        let mut env_keys: Vec<&String> = cfg.env.keys().collect();
        env_keys.sort(); // deterministic argv for tests and log diffing
        for k in env_keys {
            a.push("-e".into());
            a.push(format!("{k}={}", cfg.env[k]));
        }

        a.push("-p".into());
        a.push(format!("{port}:{port}"));
        a.push(cfg.docker_image.clone());

        a.push("python3".into());
        a.push("-m".into());
        a.push("sglang.launch_server".into());
        if cfg.trust_remote_code {
            a.push("--trust-remote-code".into());
        }
        a.push("--model-path".into());
        a.push(cfg.model_path.clone());

        let served = cfg
            .served_model_name
            .clone()
            .unwrap_or_else(|| profile_name.to_string());
        a.push("--served-model-name".into());
        a.push(served);

        macro_rules! opt {
            ($flag:literal, $val:expr) => {
                if let Some(v) = &$val {
                    a.push($flag.into());
                    a.push(v.to_string());
                }
            };
        }
        opt!("--kv-cache-dtype", cfg.kv_cache_dtype);
        opt!("--mem-fraction-static", cfg.mem_fraction_static);
        opt!("--attention-backend", cfg.attention_backend);
        opt!("--max-running-requests", cfg.max_running_requests);
        opt!("--cuda-graph-max-bs", cfg.cuda_graph_max_bs);
        opt!(
            "--cuda-graph-backend-prefill",
            cfg.cuda_graph_backend_prefill
        );
        opt!("--chunked-prefill-size", cfg.chunked_prefill_size);
        opt!("--context-length", cfg.context_length);
        opt!("--max-mamba-cache-size", cfg.max_mamba_cache_size);
        opt!("--mamba-ssm-dtype", cfg.mamba_ssm_dtype);
        opt!(
            "--mamba-radix-cache-strategy",
            cfg.mamba_radix_cache_strategy
        );
        opt!("--speculative-algorithm", cfg.speculative_algorithm);
        opt!("--speculative-draft-model-path", cfg.draft_model_path);
        opt!(
            "--speculative-num-draft-tokens",
            cfg.speculative_num_draft_tokens
        );
        opt!("--reasoning-parser", cfg.reasoning_parser);
        opt!("--tool-call-parser", cfg.tool_call_parser);

        if cfg.enable_metrics {
            a.push("--enable-metrics".into());
        }

        if cfg.language_model_only {
            a.push("--json-model-override-args".into());
            // ONE argv element, inner quotes intact.
            a.push(r#"{"language_model_only":true}"#.into());
        }

        a.extend(cfg.extra_args.iter().cloned());

        a.push("--host".into());
        a.push("0.0.0.0".into());
        a.push("--port".into());
        a.push(port);

        Ok(a)
    }

    async fn spawn_log_capture(&self, name: String, container_id: String) {
        let log_buffer = self.log_buffer.clone();
        let daemon_error_tx = self.daemon_error_tx.clone();

        let handle = tokio::spawn(async move {
            let child_result = tokio::process::Command::new("docker")
                .args(["logs", "-f", "--tail", "0", &name])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn();

            let mut child = match child_result {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "failed to spawn docker logs for SGLang");
                    return;
                }
            };

            // SGLang writes its startup and per-batch lines to stderr, so both
            // streams must be tailed or the interesting half is invisible.
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            let mut tasks: Vec<JoinHandle<()>> = Vec::new();
            for stream in [
                stdout.map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
                stderr.map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
            ]
            .into_iter()
            .flatten()
            {
                let lb = log_buffer.clone();
                let tx = daemon_error_tx.clone();
                let cid = container_id.clone();
                tasks.push(tokio::spawn(async move {
                    let mut lines = BufReader::new(stream).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if is_cuda_error(&line) {
                            tracing::error!("CUDA error detected in SGLang logs: {line}");
                            if let Some(tx) = &tx {
                                let _ = tx.send(Some(BackendErrorEvent {
                                    backend_type: BackendType::Sglang,
                                    pid: None,
                                    container_id: Some(cid.clone()),
                                }));
                            }
                        }
                        lb.push(format!("[sglang] {line}"));
                    }
                }));
            }

            let _ = child.wait().await;
            for t in tasks {
                t.abort();
            }
            tracing::info!("SGLang log capture stream ended (container stopped)");
        });

        if let Some(old) = self.log_task.lock().await.replace(handle) {
            old.abort();
        }
    }
}

#[async_trait]
impl InferenceBackend for SglangBackend {
    fn backend_type(&self) -> BackendType {
        BackendType::Sglang
    }

    async fn start(&self, config: &Config, profile: &str) -> Result<BackendInfo> {
        let prof = config
            .profiles
            .get(profile)
            .ok_or_else(|| Error::ProfileNotFound(profile.into()))?;

        // Config errors before any Docker work, matching VllmBackend's ordering.
        prof.validate_backends(profile)
            .map_err(Error::ConfigValidation)?;
        let argv = Self::build_docker_argv(profile, prof)?;

        Self::check_docker_available().await?;

        let name = Self::container_name_for(profile);
        // A name kept from an earlier start of another profile (its removal
        // failed) is the only handle on that container. Remove it before this
        // start overwrites the name.
        if self
            .container_name
            .lock()
            .await
            .as_deref()
            .is_some_and(|recorded| recorded != name)
        {
            self.stop().await?;
        }
        Self::remove_stale_container(&name).await;

        tracing::info!(profile, container = %name, "starting SGLang via docker run");

        // Record the name before `docker run` can create anything. The name is
        // fixed, so stop() can remove the container by it even if this start is
        // abandoned while it is still pulling or being discovered.
        *self.container_name.lock().await = Some(name.clone());

        let mut child = tokio::process::Command::new("docker")
            .args(&argv)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            // Aborting the supervisor below must take the attached client with
            // it; otherwise a failed first run leaves `docker run` blocked.
            .kill_on_drop(true)
            .spawn()
            .map_err(Error::Io)?;

        // `docker run` without -d stays attached; detach the supervisor task and
        // let readiness be decided by the health endpoint.
        let name_for_wait = name.clone();
        let run_task = tokio::spawn(async move {
            if let Some(stderr) = child.stderr.take() {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    tracing::debug!(container = %name_for_wait, "docker run: {l}");
                }
            }
            let _ = child.wait().await;
        });
        // A start() that never reached a stop() must not leak the previous
        // supervisor; abort any task this replaces.
        if let Some(old) = self.run_task.lock().await.replace(run_task) {
            old.abort();
        }

        let cid = {
            // The container needs a moment to exist before inspect succeeds, and
            // a first run pulls the image here: multi-GB, potentially minutes.
            // Keep polling while the `docker run` client is alive instead of
            // giving up after a fixed short window; a client that has exited
            // without a container appearing (bad argv, failed pull) fails now.
            let deadline = tokio::time::Instant::now() + SGLANG_CONTAINER_APPEAR_TIMEOUT;
            let mut last_err = None;
            let found = loop {
                match Self::container_id_for(&name).await {
                    Ok(id) => break Some(id),
                    Err(e) => last_err = Some(e),
                }

                let run_finished = match self.run_task.lock().await.as_ref() {
                    Some(task) => task.is_finished(),
                    None => true,
                };
                if run_finished || tokio::time::Instant::now() >= deadline {
                    break None;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            };
            match found {
                Some(id) => id,
                None => {
                    // Nothing else will reap this client; end it before removing
                    // any container it managed to create.
                    if let Some(task) = self.run_task.lock().await.take() {
                        task.abort();
                    }
                    Self::remove_stale_container(&name).await;
                    *self.container_name.lock().await = None;
                    return Err(last_err.unwrap_or_else(|| {
                        Error::ConfigValidation(
                            "SGLang container did not appear after docker run".into(),
                        )
                    }));
                }
            }
        };
        tracing::info!(container_id = %cid, "SGLang container started");

        let backend_info = BackendInfo {
            start_ticks: None,
            pid: None,
            container_id: Some(cid.clone()),
            port: prof.port,
            profile: profile.to_string(),
            started_at: Utc::now(),
            backend_type: BackendType::Sglang,
            command_line: argv.clone(),
            exe_path: None,
        };

        *self.container_name.lock().await = Some(name.clone());
        *self.container_id.lock().await = Some(cid.clone());
        *self.info.lock().await = Some(backend_info.clone());

        self.spawn_log_capture(name.clone(), cid.clone()).await;

        match wait_for_health_or_liveness(
            prof.port,
            SGLANG_HEALTH_TIMEOUT,
            CONTAINER_LIVENESS_INTERVAL,
            || Self::is_container_running_named(&name),
        )
        .await
        {
            HealthWait::Healthy => {
                tracing::info!(profile, port = prof.port, "SGLang health check passed")
            }
            outcome => {
                let (reason, detail) = match &outcome {
                    HealthWait::ContainerGone => (
                        "container exited during startup",
                        format!(
                            "SGLang container '{name}' ({cid}) exited before it became healthy"
                        ),
                    ),
                    HealthWait::TimedOut(e) => (
                        "health check timed out",
                        format!(
                            "SGLang container did not become healthy within {SGLANG_HEALTH_TIMEOUT:?} \
                             (weight load plus CUDA graph capture is routinely 60-90 s, longer on a \
                             cold page cache): {e}"
                        ),
                    ),
                    HealthWait::Healthy => unreachable!("healthy branch handled above"),
                };
                tracing::error!(
                    container = %name,
                    container_id = %cid,
                    reason,
                    "SGLang start failed, cleaning up"
                );
                // The container is not started with --rm precisely so a crash
                // stays diagnosable; report its output before destroying it.
                let tail = Self::container_log_tail(&name, 60).await;
                report_log_tail(&name, reason, tail, &self.log_buffer);

                // Keep the identity unless the container is provably gone, so a
                // later stop() can retry instead of reporting success while the
                // container still holds the GPU.
                match Self::remove_container(&name).await {
                    Ok(()) => {
                        if let Some(t) = self.log_task.lock().await.take() {
                            t.abort();
                        }
                        if let Some(t) = self.run_task.lock().await.take() {
                            t.abort();
                        }
                        *self.container_name.lock().await = None;
                        *self.container_id.lock().await = None;
                        *self.info.lock().await = None;
                    }
                    Err(remove_err) => {
                        tracing::error!(
                            container = %name,
                            error = %remove_err,
                            "failed to remove the unhealthy SGLang container; keeping its \
                             identity so stop() can retry"
                        );
                    }
                }
                return Err(Error::ConfigValidation(detail));
            }
        }

        Ok(backend_info)
    }

    async fn stop(&self) -> Result<()> {
        // Teardown is by container name, so the attached `docker run` client has
        // no remaining job. Abort it (and, via kill_on_drop, its child) first,
        // even with no name recorded, so it cannot create a container after we
        // return; a failed stop below keeps the identity and retries by name.
        if let Some(task) = self.run_task.lock().await.take() {
            task.abort();
        }

        let name = self.container_name.lock().await.clone();
        let Some(name) = name else {
            return Ok(());
        };

        tracing::info!(container = %name, "stopping SGLang container");

        let out = tokio::process::Command::new("docker")
            .args(["stop", "-t", "20", &name])
            .output()
            .await
            .map_err(Error::Io)?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            // Already gone is success; anything else must not clear state, or we
            // would forget a container that is still holding the GPU.
            let lower = stderr.to_ascii_lowercase();
            if !(lower.contains("no such container") || lower.contains("is not running")) {
                return Err(Error::ConfigValidation(format!(
                    "failed to stop SGLang container: {}",
                    sanitize_docker_error(&stderr)
                )));
            }
        }

        // Containers are not started with --rm (see build_docker_argv), so this is
        // what actually removes them -- both after a clean stop and after a crash
        // whose logs have since been read.
        Self::remove_stale_container(&name).await;

        if let Some(t) = self.log_task.lock().await.take() {
            t.abort();
        }
        *self.container_name.lock().await = None;
        *self.container_id.lock().await = None;
        *self.info.lock().await = None;

        Ok(())
    }

    async fn is_running(&self) -> bool {
        let name = self.container_name.lock().await.clone();
        match name {
            Some(n) => Self::is_container_running_named(&n).await,
            None => false,
        }
    }

    async fn process_info(&self) -> Option<BackendInfo> {
        self.info.lock().await.clone()
    }

    async fn adopt(&self, info: BackendInfo) -> Result<()> {
        let cid = info.container_id.clone().ok_or_else(|| {
            Error::ConfigValidation("container_id required for SglangBackend adopt".into())
        })?;
        let name = Self::container_name_for(&info.profile);

        tracing::info!(container_id = %cid, profile = %info.profile, "adopting existing SGLang container");

        if !Self::is_container_running_named(&name).await {
            return Err(Error::ConfigValidation(format!(
                "cannot adopt SGLang container '{name}': container is not running"
            )));
        }

        let running_id = Self::container_id_for(&name).await?;
        // Short (12-char) vs full (64-char) IDs, either direction.
        if !running_id.starts_with(cid.as_str()) && !cid.starts_with(running_id.as_str()) {
            return Err(Error::ConfigValidation(format!(
                "cannot adopt SGLang container '{name}': running container ID '{running_id}' \
                 does not match recorded '{cid}'"
            )));
        }

        *self.container_name.lock().await = Some(name.clone());
        *self.container_id.lock().await = Some(cid.clone());
        *self.info.lock().await = Some(info);

        self.spawn_log_capture(name, cid).await;

        Ok(())
    }

    async fn to_server_state(&self) -> ServerState {
        let container_running = self.is_running().await;
        let info = self.info.lock().await.clone();

        match (container_running, info) {
            (true, Some(info)) => ServerState::Running {
                start_ticks: None,
                profile: info.profile,
                pid: 0, // container-based backend, no host PID
                port: info.port,
                since: info.started_at,
                command_line: info.command_line,
                exe_path: None,
                backend_type: BackendType::Sglang,
                container_id: info.container_id,
            },
            _ => ServerState::Stopped,
        }
    }

    fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    fn set_draining(&self, draining: bool) {
        self.draining.store(draining, Ordering::SeqCst);
    }
}

// ── Backend factory ──────────────────────────────────────────────────

/// Create the appropriate backend implementation based on the profile's backend type.
///
/// Returns `LlamaServerBackend` for `LlamaServer` profiles, `VllmBackend` for
/// `Vllm`, `SglangBackend` for `Sglang`, and `CommandBackend` for `Command`.
pub fn create_backend(
    profile: &Profile,
    log_buffer: Arc<LogBuffer>,
) -> Result<Box<dyn InferenceBackend>> {
    create_backend_with_error_notifier(profile, log_buffer, None)
}

/// Create a backend and optionally forward CUDA errors to a daemon-level watcher.
pub fn create_backend_with_error_notifier(
    profile: &Profile,
    log_buffer: Arc<LogBuffer>,
    daemon_error_tx: Option<watch::Sender<Option<BackendErrorEvent>>>,
) -> Result<Box<dyn InferenceBackend>> {
    match profile.backend_type() {
        BackendType::LlamaServer => Ok(Box::new(LlamaServerBackend::new_with_error_notifier(
            log_buffer,
            daemon_error_tx,
        ))),
        BackendType::Vllm => {
            let compose_path = compose::compose_file_path()?;
            Ok(Box::new(VllmBackend::new_with_error_notifier(
                compose_path,
                log_buffer,
                daemon_error_tx,
            )))
        }
        BackendType::Sglang => Ok(Box::new(SglangBackend::new_with_error_notifier(
            log_buffer,
            daemon_error_tx,
        ))),
        BackendType::Command => Ok(Box::new(CommandBackend::new_with_error_notifier(
            log_buffer,
            daemon_error_tx,
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // InferenceBackend is object-safe, Send + Sync
    #[test]
    fn test_trait_is_object_safe_send_sync() {
        // This test verifies at compile time that InferenceBackend can be used
        // as a trait object with Send + Sync bounds.
        fn _assert_object_safe(_: Box<dyn InferenceBackend>) {}
        fn _assert_send_sync<T: Send + Sync>() {}
        // If this compiles, the trait is object-safe and the bounds are satisfied.
        // Box<dyn InferenceBackend> is Send + Sync because the trait requires Send + Sync.
    }

    // === BackendInfo serde roundtrip
    #[test]
    fn test_backend_info_serde_roundtrip() {
        let info = BackendInfo {
            start_ticks: None,
            pid: Some(12345),
            container_id: None,
            port: 8081,
            profile: "fast".into(),
            started_at: Utc::now(),
            backend_type: BackendType::LlamaServer,
            command_line: vec!["llama-server".into(), "-ngl".into(), "99".into()],
            exe_path: Some(PathBuf::from("/usr/bin/llama-server")),
        };

        let json = serde_json::to_string(&info).unwrap();
        let restored: BackendInfo = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.pid, Some(12345));
        assert_eq!(restored.container_id, None);
        assert_eq!(restored.port, 8081);
        assert_eq!(restored.profile, "fast");
        assert_eq!(restored.backend_type, BackendType::LlamaServer);
        assert_eq!(restored.command_line.len(), 3);
        assert_eq!(
            restored.exe_path,
            Some(PathBuf::from("/usr/bin/llama-server"))
        );
    }

    // === BackendInfo with vLLM fields
    #[test]
    fn test_backend_info_vllm_serde() {
        let info = BackendInfo {
            start_ticks: None,
            pid: None,
            container_id: Some("abc123def456".into()),
            port: 8081,
            profile: "vllm_prod".into(),
            started_at: Utc::now(),
            backend_type: BackendType::Vllm,
            command_line: vec!["--model".into(), "test/model".into()],
            exe_path: None,
        };

        let json = serde_json::to_string(&info).unwrap();
        let restored: BackendInfo = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.pid, None);
        assert_eq!(restored.container_id.as_deref(), Some("abc123def456"));
        assert_eq!(restored.backend_type, BackendType::Vllm);
        assert_eq!(restored.exe_path, None);
    }

    // === BackendInfo backward compat: missing optional fields
    #[test]
    fn test_backend_info_deserialize_missing_optional_fields() {
        // Simulate a minimal JSON without optional fields
        let json = r#"{
            "pid": 1234,
            "port": 8081,
            "profile": "fast",
            "started_at": "2025-01-01T00:00:00Z",
            "backend_type": "llama_server"
        }"#;
        let info: BackendInfo = serde_json::from_str(json).unwrap();

        assert_eq!(info.pid, Some(1234));
        assert_eq!(info.container_id, None);
        assert_eq!(info.port, 8081);
        assert_eq!(info.profile, "fast");
        assert_eq!(info.backend_type, BackendType::LlamaServer);
        assert!(info.command_line.is_empty());
        assert_eq!(info.exe_path, None);
    }

    // BackendType default is LlamaServer
    #[test]
    fn test_backend_type_default_is_llama_server() {
        assert_eq!(BackendType::default(), BackendType::LlamaServer);
    }

    // LlamaServerBackend implements InferenceBackend
    #[test]
    fn test_llama_server_backend_implements_trait() {
        // Compile-time check: LlamaServerBackend can be used as Box<dyn InferenceBackend>
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);
        let _boxed: Box<dyn InferenceBackend> = Box::new(backend);
        // If this compiles, the trait is fully implemented.
    }

    // stop() is no-op when idle (no process running)
    #[tokio::test]
    async fn test_llama_server_backend_stop_noop_when_idle() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        // stop() on a fresh backend should be a no-op and return Ok
        let result = backend.stop().await;
        assert!(result.is_ok(), "stop() should be no-op when idle");
    }

    // is_running() is false when idle
    #[tokio::test]
    async fn test_llama_server_backend_not_running_when_idle() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        assert!(
            !backend.is_running().await,
            "should not be running when idle"
        );
    }

    // === process_info is None when idle
    #[tokio::test]
    async fn test_llama_server_backend_process_info_none_when_idle() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        assert!(
            backend.process_info().await.is_none(),
            "process_info should be None when idle"
        );
    }

    // === to_server_state returns Stopped when idle
    #[tokio::test]
    async fn test_llama_server_backend_to_server_state_stopped_when_idle() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        let state = backend.to_server_state().await;
        assert!(
            matches!(state, ServerState::Stopped),
            "should be Stopped when idle, got {state:?}"
        );
    }

    // === is_draining defaults to false
    #[test]
    fn test_llama_server_backend_not_draining_by_default() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        assert!(!backend.is_draining(), "should not be draining by default");
    }

    // === set_draining toggles drain flag
    #[test]
    fn test_llama_server_backend_set_draining() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        assert!(!backend.is_draining(), "should start non-draining");
        backend.set_draining(true);
        assert!(
            backend.is_draining(),
            "should be draining after set_draining(true)"
        );
        backend.set_draining(false);
        assert!(
            !backend.is_draining(),
            "should not be draining after set_draining(false)"
        );
    }

    // adopt() registers PID for orphan recovery
    #[tokio::test]
    async fn test_llama_server_backend_adopt() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        // Adopt info for the current process (which is alive)
        let info = BackendInfo {
            start_ticks: None,
            pid: Some(std::process::id()),
            container_id: None,
            port: 8081,
            profile: "test_profile".into(),
            started_at: Utc::now(),
            backend_type: BackendType::LlamaServer,
            command_line: vec!["llama-server".into()],
            exe_path: Some(PathBuf::from("/usr/bin/llama-server")),
        };

        let result = backend.adopt(info.clone()).await;
        assert!(result.is_ok(), "adopt should succeed");

        // After adopt, process_info should return the adopted info
        let adopted = backend.process_info().await;
        assert!(adopted.is_some(), "should have process_info after adopt");
        let adopted = adopted.unwrap();
        assert_eq!(adopted.pid, Some(std::process::id()));
        assert_eq!(adopted.port, 8081);
        assert_eq!(adopted.profile, "test_profile");
        assert_eq!(adopted.backend_type, BackendType::LlamaServer);
        assert_eq!(adopted.container_id, None);
    }

    // adopt makes is_running() true when PID alive
    #[tokio::test]
    async fn test_llama_server_backend_adopt_makes_running() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        // Adopt our own PID (definitely alive)
        let info = BackendInfo {
            start_ticks: None,
            pid: Some(std::process::id()),
            container_id: None,
            port: 8081,
            profile: "test".into(),
            started_at: Utc::now(),
            backend_type: BackendType::LlamaServer,
            command_line: vec![],
            exe_path: Some(PathBuf::from("/test")),
        };

        backend.adopt(info).await.unwrap();
        assert!(
            backend.is_running().await,
            "should be running after adopting a live PID"
        );
    }

    // adopt with dead PID makes is_running() false
    #[tokio::test]
    async fn test_llama_server_backend_adopt_dead_pid_not_running() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        // Adopt a non-existent PID
        let info = BackendInfo {
            start_ticks: None,
            pid: Some(999_999_999),
            container_id: None,
            port: 8081,
            profile: "test".into(),
            started_at: Utc::now(),
            backend_type: BackendType::LlamaServer,
            command_line: vec![],
            exe_path: Some(PathBuf::from("/test")),
        };

        backend.adopt(info).await.unwrap();
        assert!(
            !backend.is_running().await,
            "should NOT be running with a dead PID"
        );
    }

    // start() returns BackendInfo with correct fields
    // This test starts an actual process (using /bin/sleep as a stand-in for llama-server).
    // It verifies the BackendInfo fields are populated correctly.
    #[tokio::test]
    async fn test_llama_server_backend_start_returns_correct_backend_info() {
        // Use a tiny shell script instead of /bin/sleep directly so it stays
        // alive even when resolve_command_line() appends many llama-server args.
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("fake_llama_server.sh");
        write_test_script(&script_path, "#!/bin/sh\nsleep 300\n");

        let config = make_backend_test_config(script_path.to_str().unwrap(), 19999);

        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        let result = backend.start(&config, "test").await;
        assert!(result.is_ok(), "start should succeed: {:?}", result.err());

        let info = result.unwrap();

        // Verify BackendInfo fields
        assert!(info.pid.is_some(), "pid should be set for llama-server");
        assert!(info.pid.unwrap() > 0, "pid should be positive");
        assert_eq!(info.container_id, None, "container_id should be None");
        assert_eq!(info.port, 19999);
        assert_eq!(info.profile, "test");
        assert_eq!(info.backend_type, BackendType::LlamaServer);
        assert!(
            !info.command_line.is_empty(),
            "command_line should be populated"
        );
        // The script is interpreted, so exe_path is the shell running it, read
        // from /proc/<pid>/exe at spawn.
        let exe = info.exe_path.clone().expect("exe_path should be set");
        assert_ne!(exe, script_path);
        assert!(exe.is_absolute() && exe.exists());

        // is_running should be true now
        assert!(backend.is_running().await, "should be running after start");

        // Clean up: stop the process
        backend.stop().await.unwrap();
        assert!(
            !backend.is_running().await,
            "should not be running after stop"
        );
    }

    // create_backend() returns correct backend type based on profile
    #[test]
    fn test_create_backend_llama_server_profile() {
        use rookery_core::config::Profile;

        let log_buffer = Arc::new(LogBuffer::new(100));

        // A profile with no vllm sub-table → LlamaServer
        let profile = Profile {
            model: "test".into(),
            port: 8081,
            llama_server: None,
            vllm: None,
            sglang: None,
            command: None,
            ctx_size: 4096,
            threads: 4,
            threads_batch: 24,
            batch_size: 4096,
            ubatch_size: 1024,
            gpu_layers: -1,
            gpu_index: None,
            cache_type_k: "q8_0".into(),
            cache_type_v: "q8_0".into(),
            flash_attention: true,
            reasoning_budget: 0,
            chat_template: None,
            temp: 0.7,
            top_p: 0.8,
            top_k: 20,
            min_p: 0.0,
            aliases: vec![],
            extra_args: vec![],
        };

        // Should return Ok with LlamaServerBackend
        let backend =
            create_backend(&profile, log_buffer).expect("should succeed for llama-server");
        // We can verify it works by checking initial state
        assert!(!backend.is_draining());
    }

    // create_backend() returns VllmBackend for Vllm profile
    #[test]
    fn test_create_backend_vllm_profile_returns_ok() {
        use rookery_core::config::{Profile, VllmConfig};

        let log_buffer = Arc::new(LogBuffer::new(100));

        let profile = Profile {
            sglang: None,
            command: None,
            model: "test".into(),
            port: 8081,
            llama_server: None,
            vllm: Some(VllmConfig {
                docker_image: "vllm/vllm-openai:latest".into(),
                gpu_memory_utilization: 0.9,
                max_num_seqs: None,
                max_num_batched_tokens: None,
                max_model_len: None,
                quantization: None,
                tool_call_parser: None,
                kv_cache_dtype: None,
                extra_args: vec![],
            }),
            ctx_size: 4096,
            threads: 4,
            threads_batch: 24,
            batch_size: 4096,
            ubatch_size: 1024,
            gpu_layers: -1,
            gpu_index: None,
            cache_type_k: "q8_0".into(),
            cache_type_v: "q8_0".into(),
            flash_attention: true,
            reasoning_budget: 0,
            chat_template: None,
            temp: 0.7,
            top_p: 0.8,
            top_k: 20,
            min_p: 0.0,
            aliases: vec![],
            extra_args: vec![],
        };

        // Should return Ok with VllmBackend
        let backend =
            create_backend(&profile, log_buffer).expect("should succeed for vLLM profile");
        // Verify it's functional (draining defaults to false)
        assert!(!backend.is_draining());
    }

    // === Conversion helpers: process_info <-> backend_info roundtrip
    #[test]
    fn test_process_info_to_backend_info_conversion() {
        let pinfo = ProcessInfo {
            start_ticks: None,
            pid: 42,
            port: 8081,
            profile: "fast".into(),
            started_at: Utc::now(),
            command_line: vec!["llama-server".into(), "--port".into(), "8081".into()],
            exe_path: PathBuf::from("/usr/bin/llama-server"),
        };

        let binfo = process_info_to_backend_info(&pinfo, BackendType::LlamaServer);
        assert_eq!(binfo.pid, Some(42));
        assert_eq!(binfo.container_id, None);
        assert_eq!(binfo.port, 8081);
        assert_eq!(binfo.profile, "fast");
        assert_eq!(binfo.backend_type, BackendType::LlamaServer);
        assert_eq!(binfo.command_line, pinfo.command_line);
        assert_eq!(binfo.exe_path, Some(pinfo.exe_path));
    }

    #[test]
    fn test_backend_info_to_process_info_conversion() {
        let binfo = BackendInfo {
            start_ticks: None,
            pid: Some(42),
            container_id: None,
            port: 8081,
            profile: "fast".into(),
            started_at: Utc::now(),
            backend_type: BackendType::LlamaServer,
            command_line: vec!["llama-server".into()],
            exe_path: Some(PathBuf::from("/usr/bin/llama-server")),
        };

        let pinfo = backend_info_to_process_info(&binfo).expect("should succeed with pid present");
        assert_eq!(pinfo.pid, 42);
        assert_eq!(pinfo.port, 8081);
        assert_eq!(pinfo.profile, "fast");
        assert_eq!(pinfo.command_line, binfo.command_line);
        assert_eq!(pinfo.exe_path, PathBuf::from("/usr/bin/llama-server"));
    }

    #[test]
    fn test_backend_info_to_process_info_missing_pid_returns_err() {
        let binfo = BackendInfo {
            start_ticks: None,
            pid: None,
            container_id: None,
            port: 8081,
            profile: "test".into(),
            started_at: Utc::now(),
            backend_type: BackendType::LlamaServer,
            command_line: vec![],
            exe_path: None,
        };

        let result = backend_info_to_process_info(&binfo);
        assert!(result.is_err(), "should return Err when pid is None");
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("pid required"),
            "error should mention pid required, got: {err}"
        );
    }

    // stop() after adopt() with valid PID completes without error
    //
    // After adopting a process by PID (no child handle), stop() should complete
    // successfully using the kill-by-PID fallback path. This tests the orphan
    // stop scenario where the daemon restarted and adopted a running process.
    #[tokio::test]
    async fn test_stop_after_adopt_completes_ok() {
        // Spawn a real process (sleep 60) so we can adopt and stop it
        let child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .expect("failed to spawn sleep process");
        let pid = child.id().expect("no PID for child");

        // Drop the child handle — simulates daemon restart where we lose the handle
        drop(child);

        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        let info = BackendInfo {
            start_ticks: None,
            pid: Some(pid),
            container_id: None,
            port: 8081,
            profile: "test".into(),
            started_at: Utc::now(),
            backend_type: BackendType::LlamaServer,
            command_line: vec!["sleep".into(), "60".into()],
            exe_path: Some(PathBuf::from("/bin/sleep")),
        };

        backend.adopt(info).await.unwrap();
        assert!(
            backend.is_running().await,
            "adopted process should be running"
        );

        // stop() should complete without error using kill-by-PID path
        let result = backend.stop().await;
        assert!(
            result.is_ok(),
            "stop() after adopt should succeed: {:?}",
            result.err()
        );

        // After stop, should no longer be running
        assert!(
            !backend.is_running().await,
            "should not be running after stop"
        );
        assert!(
            backend.process_info().await.is_none(),
            "process_info should be None after stop"
        );
    }

    // adopt stores info, process_info returns it, stop uses kill-by-PID
    //
    // Comprehensive test for the orphan recovery flow:
    // 1. adopt() stores the BackendInfo (no child handle)
    // 2. process_info() returns the adopted info with correct fields
    // 3. stop() falls back to kill-by-PID (SIGTERM→wait→SIGKILL) since there's no child handle
    #[tokio::test]
    async fn test_adopt_stores_info_and_stop_uses_pid_kill() {
        // Spawn a real process to adopt
        let child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .expect("failed to spawn sleep process");
        let pid = child.id().expect("no PID for child");

        // Drop child handle — this is the key: after adopt, stop() must use kill-by-PID
        drop(child);

        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        let started_at = Utc::now();
        let info = BackendInfo {
            start_ticks: None,
            pid: Some(pid),
            container_id: None,
            port: 9090,
            profile: "adopted_profile".into(),
            started_at,
            backend_type: BackendType::LlamaServer,
            command_line: vec!["sleep".into(), "60".into()],
            exe_path: Some(PathBuf::from("/bin/sleep")),
        };

        // 1. adopt() stores the info
        backend.adopt(info).await.unwrap();

        // 2. process_info() returns the adopted info
        let adopted = backend
            .process_info()
            .await
            .expect("should have info after adopt");
        assert_eq!(adopted.pid, Some(pid));
        assert_eq!(adopted.port, 9090);
        assert_eq!(adopted.profile, "adopted_profile");
        assert_eq!(adopted.backend_type, BackendType::LlamaServer);
        assert_eq!(adopted.container_id, None);

        // Process should be alive
        let proc_path = std::path::PathBuf::from(format!("/proc/{pid}"));
        assert!(proc_path.exists(), "process should be alive before stop");

        // 3. stop() uses kill-by-PID (no child handle available)
        backend.stop().await.unwrap();

        // Give the OS a moment to clean up
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Process should be dead
        assert!(
            !proc_path.exists(),
            "process should be dead after stop via PID kill"
        );
        assert!(
            !backend.is_running().await,
            "should not be running after stop"
        );
        assert!(
            backend.process_info().await.is_none(),
            "info cleared after stop"
        );
    }

    // Canary-relevant trait methods work on LlamaServerBackend
    //
    // The inference canary uses two trait methods: to_server_state() and
    // is_draining(). This test verifies both work correctly on
    // LlamaServerBackend, which is the foundation for the canary integration.
    #[tokio::test]
    async fn test_canary_trait_methods_on_llama_server_backend() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        // to_server_state() — canary checks this to determine if backend is Running
        let state = backend.to_server_state().await;
        assert!(
            matches!(state, ServerState::Stopped),
            "idle backend should report Stopped to canary"
        );

        // is_draining() — canary skips health checks during drain
        assert!(
            !backend.is_draining(),
            "fresh backend should not be draining (canary would skip checks)"
        );

        // set_draining works correctly for canary drain awareness
        backend.set_draining(true);
        assert!(
            backend.is_draining(),
            "canary should see draining=true during swap"
        );
        backend.set_draining(false);
        assert!(
            !backend.is_draining(),
            "canary should see draining=false after swap completes"
        );
    }

    // ── VllmBackend tests ─────────────────────────────────────────────

    // VllmBackend implements InferenceBackend trait
    #[test]
    fn test_vllm_backend_implements_trait() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(PathBuf::from("/tmp/test-compose.yml"), log_buffer);
        // Compile-time check: VllmBackend can be used as Box<dyn InferenceBackend>
        let _boxed: Box<dyn InferenceBackend> = Box::new(backend);
    }

    // === VllmBackend initial state
    #[tokio::test]
    async fn test_vllm_backend_not_running_when_idle() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(PathBuf::from("/tmp/test-compose.yml"), log_buffer);
        assert!(
            !backend.is_running().await,
            "should not be running when idle"
        );
    }

    #[tokio::test]
    async fn test_vllm_backend_process_info_none_when_idle() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(PathBuf::from("/tmp/test-compose.yml"), log_buffer);
        assert!(
            backend.process_info().await.is_none(),
            "process_info should be None when idle"
        );
    }

    #[tokio::test]
    async fn test_vllm_backend_to_server_state_stopped_when_idle() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(PathBuf::from("/tmp/test-compose.yml"), log_buffer);
        let state = backend.to_server_state().await;
        assert!(
            matches!(state, ServerState::Stopped),
            "should be Stopped when idle, got {state:?}"
        );
    }

    // stop() is no-op when not running
    #[tokio::test]
    async fn test_vllm_backend_stop_noop_when_idle() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(PathBuf::from("/tmp/test-compose.yml"), log_buffer);
        let result = backend.stop().await;
        assert!(result.is_ok(), "stop() should be no-op when idle");
    }

    // === VllmBackend drain flag
    #[test]
    fn test_vllm_backend_not_draining_by_default() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(PathBuf::from("/tmp/test-compose.yml"), log_buffer);
        assert!(!backend.is_draining(), "should not be draining by default");
    }

    #[test]
    fn test_vllm_backend_set_draining() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(PathBuf::from("/tmp/test-compose.yml"), log_buffer);
        assert!(!backend.is_draining());
        backend.set_draining(true);
        assert!(backend.is_draining());
        backend.set_draining(false);
        assert!(!backend.is_draining());
    }

    // is_running() checks container state, NOT /proc PID
    //
    // VllmBackend.is_running() checks Docker container status (via compose ps),
    // not /proc/{pid}. This test verifies the code path by checking is_running()
    // on a backend with no container ID (should be false without checking any PID).
    #[tokio::test]
    async fn test_vllm_backend_is_running_uses_container_check_not_pid() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(PathBuf::from("/tmp/test-compose.yml"), log_buffer);

        // No container set — is_running must be false without checking /proc
        assert!(
            !backend.is_running().await,
            "is_running should be false when no container_id is set"
        );

        // Set a fake container ID but with a non-existent compose file
        // is_running will try docker compose ps and fail → returns false
        *backend.container_id.lock().await = Some("fake_container_id".into());
        // is_running will check container status via docker compose, not /proc
        let running = backend.is_running().await;
        assert!(
            !running,
            "is_running should be false when container is not actually running"
        );
    }

    // Docker unavailable produces clear error
    //
    // When Docker is not available (simulated by a non-existent compose file
    // that can't reach Docker), VllmBackend methods should return user-friendly
    // errors instead of raw subprocess stderr.
    #[tokio::test]
    async fn test_vllm_backend_docker_unavailable_clear_error() {
        // Test the check_docker_available function indirectly.
        // If Docker IS available in this environment, the check succeeds.
        // If Docker is NOT available, the check returns a user-friendly error.
        // Either way, the error message should NOT contain raw stderr.
        let result = VllmBackend::check_docker_available().await;
        match result {
            Ok(()) => {
                // Docker is available — test the stop path with non-existent compose
                // to verify error messages are user-friendly
            }
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("Docker") || msg.contains("docker"),
                    "error should mention Docker, got: {msg}"
                );
                // Should not contain raw process stderr or confusing output
                assert!(
                    !msg.contains("No such file") && !msg.contains("ENOENT"),
                    "error should be user-friendly, not raw stderr: {msg}"
                );
            }
        }
    }

    // start() writes compose file and invokes docker compose up
    //
    // Verifies the compose file generation and write step of start().
    // Tests the compose file write, the docker compose -f {path} pattern,
    // and that the correct path is used. The actual docker command execution
    // is gated behind ROOKERY_INTEGRATION (requires Docker + vLLM image).
    #[tokio::test]
    async fn test_vllm_backend_start_writes_compose_file() {
        use rookery_core::config::{Config, Model, Profile, VllmConfig};
        use std::collections::HashMap;

        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(compose_path.clone(), log_buffer);

        let config = Config {
            llama_server: PathBuf::new(),
            default_profile: "vllm_test".into(),
            listen: "127.0.0.1:19999".parse().unwrap(),
            api_key: None,
            idle_timeout: None,
            models: HashMap::from([(
                "test_model".into(),
                Model {
                    source: "hf".into(),
                    repo: Some("test/model".into()),
                    file: None,
                    path: None,
                    estimated_vram_mb: None,
                },
            )]),
            profiles: HashMap::from([(
                "vllm_test".into(),
                Profile {
                    sglang: None,
                    command: None,
                    model: "test_model".into(),
                    port: 19999,
                    llama_server: None,
                    vllm: Some(VllmConfig {
                        docker_image: "vllm/vllm-openai:latest".into(),
                        gpu_memory_utilization: 0.9,
                        max_num_seqs: None,
                        max_num_batched_tokens: None,
                        max_model_len: None,
                        quantization: None,
                        tool_call_parser: None,
                        kv_cache_dtype: None,
                        extra_args: vec![],
                    }),
                    ctx_size: 4096,
                    threads: 4,
                    threads_batch: 24,
                    batch_size: 4096,
                    ubatch_size: 1024,
                    gpu_layers: -1,
                    gpu_index: None,
                    cache_type_k: "q8_0".into(),
                    cache_type_v: "q8_0".into(),
                    flash_attention: true,
                    reasoning_budget: 0,
                    chat_template: None,
                    temp: 0.7,
                    top_p: 0.8,
                    top_k: 20,
                    min_p: 0.0,
                    aliases: vec![],
                    extra_args: vec![],
                },
            )]),
            auto_start: false,
            model_dirs: vec![],
            github_token: None,
            release_check_interval: 0,
            agents: HashMap::new(),
        };

        // 1. Verify compose file generation works (the first step of start())
        let yaml = crate::compose::generate_compose(&config, "vllm_test")
            .expect("compose generation should succeed");

        // 2. Verify the file can be written to the path VllmBackend would use
        tokio::fs::write(&compose_path, &yaml).await.unwrap();
        assert!(compose_path.exists(), "compose file should be written");

        // 3. Verify the written file is valid YAML with correct structure
        let content = std::fs::read_to_string(&compose_path).unwrap();
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&content).expect("compose file should be valid YAML");
        assert!(
            parsed["services"]["vllm"].is_mapping(),
            "should have vllm service"
        );

        // 4. Verify compose_file_path is correctly stored in VllmBackend
        assert_eq!(
            backend.compose_file_path, compose_path,
            "backend should use the compose path for docker compose -f commands"
        );

        // 5. Verify docker_compose_cmd passes -f with the correct path.
        // We test this by calling ps on the compose file we just wrote.
        // This will succeed (returning empty output since no container is running)
        // and proves the -f flag is used with the correct path.
        let ps_result = backend.docker_compose_cmd(&["ps", "-q"]).await;
        assert!(
            ps_result.is_ok(),
            "docker compose -f ps should succeed on valid compose file"
        );
        let output = ps_result.unwrap();
        assert!(
            output.trim().is_empty(),
            "no containers should be running for fresh compose file"
        );
    }

    // stop() invokes docker compose down and clears state
    //
    // After setting internal state (simulating a running container), stop()
    // should clear container_id and info on successful docker compose down.
    // A valid compose file must exist so docker compose down can succeed.
    #[tokio::test]
    async fn test_vllm_backend_stop_clears_state() {
        use rookery_core::config::{Config, Model, Profile, VllmConfig};
        use std::collections::HashMap;

        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(100));

        // Write a valid compose file so docker compose down succeeds
        // (even with no running containers, `docker compose down` returns success)
        let config = Config {
            llama_server: PathBuf::new(),
            default_profile: "vllm_test".into(),
            listen: "127.0.0.1:19999".parse().unwrap(),
            api_key: None,
            idle_timeout: None,
            models: HashMap::from([(
                "test_model".into(),
                Model {
                    source: "hf".into(),
                    repo: Some("test/model".into()),
                    file: None,
                    path: None,
                    estimated_vram_mb: None,
                },
            )]),
            profiles: HashMap::from([(
                "vllm_test".into(),
                Profile {
                    sglang: None,
                    command: None,
                    model: "test_model".into(),
                    port: 19999,
                    llama_server: None,
                    vllm: Some(VllmConfig {
                        docker_image: "vllm/vllm-openai:latest".into(),
                        gpu_memory_utilization: 0.9,
                        max_num_seqs: None,
                        max_num_batched_tokens: None,
                        max_model_len: None,
                        quantization: None,
                        tool_call_parser: None,
                        kv_cache_dtype: None,
                        extra_args: vec![],
                    }),
                    ctx_size: 4096,
                    threads: 4,
                    threads_batch: 24,
                    batch_size: 4096,
                    ubatch_size: 1024,
                    gpu_layers: -1,
                    gpu_index: None,
                    cache_type_k: "q8_0".into(),
                    cache_type_v: "q8_0".into(),
                    flash_attention: true,
                    reasoning_budget: 0,
                    chat_template: None,
                    temp: 0.7,
                    top_p: 0.8,
                    top_k: 20,
                    min_p: 0.0,
                    aliases: vec![],
                    extra_args: vec![],
                },
            )]),
            auto_start: false,
            model_dirs: vec![],
            github_token: None,
            release_check_interval: 0,
            agents: HashMap::new(),
        };

        let yaml = crate::compose::generate_compose(&config, "vllm_test").unwrap();
        std::fs::write(&compose_path, &yaml).unwrap();

        let backend = VllmBackend::new(compose_path, log_buffer);

        // Simulate having a running container by setting internal state
        *backend.container_id.lock().await = Some("test_container_123".into());
        *backend.info.lock().await = Some(BackendInfo {
            start_ticks: None,
            pid: None,
            container_id: Some("test_container_123".into()),
            port: 8081,
            profile: "test".into(),
            started_at: Utc::now(),
            backend_type: BackendType::Vllm,
            command_line: vec![],
            exe_path: None,
        });

        // stop() should succeed (docker compose down succeeds on valid file with no containers)
        // and clear internal state
        let result = backend.stop().await;
        assert!(result.is_ok(), "stop() should succeed: {:?}", result.err());

        // State should be cleared
        assert!(
            backend.container_id.lock().await.is_none(),
            "container_id should be None after stop"
        );
        assert!(
            backend.info.lock().await.is_none(),
            "info should be None after stop"
        );
        assert!(
            !backend.is_running().await,
            "should not be running after stop"
        );
        assert!(
            backend.process_info().await.is_none(),
            "process_info should be None after stop"
        );
    }

    // === stop() propagates docker compose down errors and does NOT clear state
    #[tokio::test]
    async fn test_vllm_backend_stop_propagates_error_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        // Use a nonexistent compose file path to make docker compose down fail
        let compose_path = dir.path().join("nonexistent-dir").join("bad-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(compose_path, log_buffer);

        // Simulate having a running container
        *backend.container_id.lock().await = Some("test_container_err".into());
        *backend.info.lock().await = Some(BackendInfo {
            start_ticks: None,
            pid: None,
            container_id: Some("test_container_err".into()),
            port: 8081,
            profile: "test".into(),
            started_at: Utc::now(),
            backend_type: BackendType::Vllm,
            command_line: vec![],
            exe_path: None,
        });

        // stop() should fail because docker compose down fails on bad compose file
        let result = backend.stop().await;
        assert!(
            result.is_err(),
            "stop() should propagate docker compose down error"
        );

        // Internal state should NOT be cleared when docker compose down fails
        assert!(
            backend.container_id.lock().await.is_some(),
            "container_id should be preserved when stop fails"
        );
        assert!(
            backend.info.lock().await.is_some(),
            "info should be preserved when stop fails"
        );
    }

    // === VllmBackend to_server_state produces Running with Vllm type
    #[tokio::test]
    async fn test_vllm_backend_to_server_state_running() {
        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(compose_path, log_buffer);

        // Set internal state to simulate running
        let started_at = Utc::now();
        *backend.container_id.lock().await = Some("abc123".into());
        *backend.info.lock().await = Some(BackendInfo {
            start_ticks: None,
            pid: None,
            container_id: Some("abc123".into()),
            port: 8081,
            profile: "vllm_prod".into(),
            started_at,
            backend_type: BackendType::Vllm,
            command_line: vec!["--model".into(), "test/model".into()],
            exe_path: None,
        });

        // to_server_state will call is_running() which checks Docker — won't be running
        // since there's no real container. But we can verify the Stopped fallback.
        let state = backend.to_server_state().await;
        // Without a real running container, this falls back to Stopped
        assert!(matches!(state, ServerState::Stopped));
    }

    // === VllmBackend adopt requires container_id
    #[tokio::test]
    async fn test_vllm_backend_adopt_requires_container_id() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(PathBuf::from("/tmp/test-compose.yml"), log_buffer);

        let info = BackendInfo {
            start_ticks: None,
            pid: None,
            container_id: None, // Missing container_id
            port: 8081,
            profile: "test".into(),
            started_at: Utc::now(),
            backend_type: BackendType::Vllm,
            command_line: vec![],
            exe_path: None,
        };

        let result = backend.adopt(info).await;
        assert!(result.is_err(), "adopt should fail without container_id");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("container_id required"),
            "error should mention container_id requirement"
        );
    }

    // === VllmBackend process_info returns BackendInfo with container_id, pid=None
    #[tokio::test]
    async fn test_vllm_backend_process_info_has_container_id_no_pid() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(PathBuf::from("/tmp/test-compose.yml"), log_buffer);

        let info = BackendInfo {
            start_ticks: None,
            pid: None,
            container_id: Some("container_abc_123".into()),
            port: 8081,
            profile: "vllm_test".into(),
            started_at: Utc::now(),
            backend_type: BackendType::Vllm,
            command_line: vec!["--model".into(), "test/model".into()],
            exe_path: None,
        };

        // Manually set info to simulate a running state
        *backend.info.lock().await = Some(info.clone());

        let retrieved = backend.process_info().await;
        assert!(retrieved.is_some(), "should have process_info");
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.pid, None, "pid should be None for vLLM");
        assert_eq!(
            retrieved.container_id.as_deref(),
            Some("container_abc_123"),
            "container_id should be set"
        );
        assert_eq!(retrieved.port, 8081);
        assert_eq!(retrieved.profile, "vllm_test");
        assert_eq!(retrieved.backend_type, BackendType::Vllm);
    }

    // === sanitize_docker_error helper
    #[test]
    fn test_sanitize_docker_error_empty() {
        assert_eq!(sanitize_docker_error(""), "unknown error");
        assert_eq!(sanitize_docker_error("  \n  "), "unknown error");
    }

    #[test]
    fn test_sanitize_docker_error_multiline() {
        let stderr = "Error response from daemon: conflict\nsome other stuff\n";
        let msg = sanitize_docker_error(stderr);
        assert_eq!(msg, "Error response from daemon: conflict");
    }

    // === user_friendly_io_error helper
    #[test]
    fn test_user_friendly_io_error_not_found() {
        let e = std::io::Error::new(std::io::ErrorKind::NotFound, "no such file");
        assert_eq!(user_friendly_io_error(&e), "command not found");
    }

    #[test]
    fn test_user_friendly_io_error_permission() {
        let e = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        assert_eq!(user_friendly_io_error(&e), "permission denied");
    }

    // ── CUDA error detection tests ────────────────────

    // CUDA error lines trigger detection
    #[test]
    fn test_is_cuda_error_detects_cuda_error() {
        assert!(
            is_cuda_error("RuntimeError: CUDA error: out of memory"),
            "should detect 'CUDA error'"
        );
    }

    #[test]
    fn test_is_cuda_error_detects_oom_case_insensitive() {
        assert!(
            is_cuda_error(
                "torch.cuda.OutOfMemoryError: CUDA out of memory. Tried to allocate 2.00 GiB"
            ),
            "should detect 'CUDA out of memory'"
        );
    }

    #[test]
    fn test_is_cuda_error_case_insensitive() {
        assert!(is_cuda_error("CUDA ERROR: device-side assert triggered"));
        assert!(is_cuda_error("cuda error: invalid device ordinal"));
        assert!(is_cuda_error("Cuda Error: unspecified launch failure"));
        assert!(is_cuda_error("CUDA OUT OF MEMORY"));
        assert!(is_cuda_error("cuda out of memory"));
    }

    // Normal CUDA lines do NOT trigger false positives
    #[test]
    fn test_is_cuda_error_no_false_positive_device_info() {
        assert!(
            !is_cuda_error("Using CUDA device 0"),
            "'Using CUDA device 0' should NOT trigger"
        );
    }

    #[test]
    fn test_is_cuda_error_no_false_positive_cuda_version() {
        assert!(!is_cuda_error("CUDA version: 12.4"));
        assert!(!is_cuda_error("CUDA runtime version: 12.4.1"));
    }

    #[test]
    fn test_is_cuda_error_no_false_positive_gpu_init() {
        assert!(!is_cuda_error("Initializing CUDA"));
        assert!(!is_cuda_error("CUDA capability: 8.9"));
        assert!(!is_cuda_error("Number of CUDA devices: 1"));
        assert!(!is_cuda_error("CUDA available: True"));
    }

    #[test]
    fn test_is_cuda_error_no_false_positive_empty() {
        assert!(!is_cuda_error(""));
        assert!(!is_cuda_error("normal log line with no CUDA mention"));
    }

    #[test]
    fn test_is_cuda_error_no_false_positive_partial_matches() {
        // "cuda" alone should not trigger
        assert!(!is_cuda_error("cuda device count: 1"));
        // "error" alone should not trigger
        assert!(!is_cuda_error("error loading configuration"));
        // Other GPU references should not trigger
        assert!(!is_cuda_error("GPU memory: 24GB available"));
        assert!(!is_cuda_error("Found 1 CUDA-capable device(s)"));
    }

    // ── Log capture lifecycle tests ───────────────────

    // Log capture task terminated on stop()
    //
    // Verifies that stop() aborts the log capture task handle.
    #[tokio::test]
    async fn test_vllm_stop_aborts_log_task() {
        use rookery_core::config::{Config, Model, Profile, VllmConfig};
        use std::collections::HashMap;

        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(100));

        // Write a valid compose file so docker compose down succeeds
        let config = Config {
            llama_server: PathBuf::new(),
            default_profile: "vllm_test".into(),
            listen: "127.0.0.1:19999".parse().unwrap(),
            api_key: None,
            idle_timeout: None,
            models: HashMap::from([(
                "test_model".into(),
                Model {
                    source: "hf".into(),
                    repo: Some("test/model".into()),
                    file: None,
                    path: None,
                    estimated_vram_mb: None,
                },
            )]),
            profiles: HashMap::from([(
                "vllm_test".into(),
                Profile {
                    sglang: None,
                    command: None,
                    model: "test_model".into(),
                    port: 19999,
                    llama_server: None,
                    vllm: Some(VllmConfig {
                        docker_image: "vllm/vllm-openai:latest".into(),
                        gpu_memory_utilization: 0.9,
                        max_num_seqs: None,
                        max_num_batched_tokens: None,
                        max_model_len: None,
                        quantization: None,
                        tool_call_parser: None,
                        kv_cache_dtype: None,
                        extra_args: vec![],
                    }),
                    ctx_size: 4096,
                    threads: 4,
                    threads_batch: 24,
                    batch_size: 4096,
                    ubatch_size: 1024,
                    gpu_layers: -1,
                    gpu_index: None,
                    cache_type_k: "q8_0".into(),
                    cache_type_v: "q8_0".into(),
                    flash_attention: true,
                    reasoning_budget: 0,
                    chat_template: None,
                    temp: 0.7,
                    top_p: 0.8,
                    top_k: 20,
                    min_p: 0.0,
                    aliases: vec![],
                    extra_args: vec![],
                },
            )]),
            auto_start: false,
            model_dirs: vec![],
            github_token: None,
            release_check_interval: 0,
            agents: HashMap::new(),
        };

        let yaml = crate::compose::generate_compose(&config, "vllm_test").unwrap();
        std::fs::write(&compose_path, &yaml).unwrap();

        let backend = VllmBackend::new(compose_path, log_buffer);

        // Create a fake log task (a long-running sleep)
        let handle = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        });

        // Simulate having a running container + log task
        *backend.container_id.lock().await = Some("test_container".into());
        *backend.info.lock().await = Some(BackendInfo {
            start_ticks: None,
            pid: None,
            container_id: Some("test_container".into()),
            port: 8081,
            profile: "test".into(),
            started_at: Utc::now(),
            backend_type: BackendType::Vllm,
            command_line: vec![],
            exe_path: None,
        });
        *backend.log_task.lock().await = Some(handle);

        // stop() should abort the log task and succeed
        let result = backend.stop().await;
        assert!(result.is_ok(), "stop() should succeed: {:?}", result.err());

        // log_task should be None after stop
        assert!(
            backend.log_task.lock().await.is_none(),
            "log_task should be cleared after stop"
        );
    }

    // Regression: log capture must outlive a FAILED `docker compose down`.
    //
    // The abort used to run before `down`. When `down` failed transiently the
    // container kept serving with no log stream, so `is_cuda_error` never saw
    // another line and the CUDA-error channel was dead for its whole life.
    #[tokio::test]
    async fn test_vllm_stop_keeps_log_capture_when_down_fails() {
        let dir = tempfile::tempdir().unwrap();
        // Never written — `docker compose -f <missing> down` exits non-zero.
        let missing_compose = dir.path().join("does-not-exist.yml");
        let backend = VllmBackend::new(missing_compose, Arc::new(LogBuffer::new(100)));

        *backend.container_id.lock().await = Some("test_container".into());
        let handle = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        });
        *backend.log_task.lock().await = Some(handle);

        let result = backend.stop().await;
        assert!(
            result.is_err(),
            "stop() should propagate a failed `docker compose down`"
        );
        assert!(
            backend.log_task.lock().await.is_some(),
            "log capture must survive a failed `down` — the container may still \
             be running, and without the stream its CUDA errors go undetected"
        );
        assert!(
            backend.container_id.lock().await.is_some(),
            "state must not be cleared when the container may still be running"
        );
    }

    // Regression: spawn_log_capture must abort the handle it displaces.
    //
    // Dropping a JoinHandle detaches the task rather than cancelling it, so
    // overwriting the field leaked a `docker compose logs -f` child that kept
    // tailing and double-reported CUDA errors.
    #[tokio::test]
    async fn test_vllm_spawn_log_capture_aborts_previous_handle() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let backend = VllmBackend::new(
            dir.path().join("vllm-compose.yml"),
            Arc::new(LogBuffer::new(100)),
        );

        // The flag flips only if the task's future is dropped, i.e. aborted.
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = DropFlag(dropped.clone());
        let stale = tokio::spawn(async move {
            let _guard = guard;
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        });
        *backend.log_task.lock().await = Some(stale);

        backend.spawn_log_capture("new_container".into()).await;

        // Let the runtime finish cancelling the aborted task.
        for _ in 0..50 {
            if dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "the displaced log capture task should have been aborted, not detached"
        );

        if let Some(handle) = backend.log_task.lock().await.take() {
            handle.abort();
        }
    }

    // Regression: the vLLM health budget must cover a real cold start.
    //
    // 120s was copied from the llama-server path, which mmaps a local GGUF.
    // It tore down containers that were starting perfectly fine.
    #[test]
    fn test_vllm_health_timeout_covers_cold_start() {
        assert!(
            VLLM_HEALTH_TIMEOUT >= std::time::Duration::from_secs(300),
            "vLLM cold start is download + weight load + torch.compile + CUDA \
             graph capture — routinely 3-5 min for a 27B, got {VLLM_HEALTH_TIMEOUT:?}"
        );
    }

    // Log capture handles docker compose process ending gracefully
    //
    // The spawn_log_capture task should handle the subprocess ending
    // without panicking. We test this by spawning a short-lived process
    // and verifying the task completes without panic.
    #[tokio::test]
    async fn test_vllm_log_capture_handles_process_exit_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let _compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(100));

        // Simulate the log capture behavior with a short-lived subprocess
        // that exits immediately (like a container stopping)
        let log_buffer_clone = log_buffer.clone();

        let handle = tokio::spawn(async move {
            // Use a command that outputs a line and exits
            let child_result = tokio::process::Command::new("echo")
                .arg("test log line")
                .stdout(std::process::Stdio::piped())
                .spawn();

            let mut child = match child_result {
                Ok(child) => child,
                Err(_) => return,
            };

            let stdout = match child.stdout.take() {
                Some(stdout) => stdout,
                None => return,
            };

            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();

            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        log_buffer_clone.push(format!("[vllm] {line}"));
                    }
                    Ok(None) => break,
                    Err(_) => break,
                }
            }

            let _ = child.wait().await;
        });

        // Wait for the task to complete (should complete quickly and gracefully)
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;

        assert!(
            result.is_ok(),
            "log capture task should complete within timeout"
        );
        let join_result = result.unwrap();
        assert!(
            join_result.is_ok(),
            "log capture task should not panic: {:?}",
            join_result.err()
        );

        // The output should have been captured with [vllm] prefix
        let lines = log_buffer.last_n(10);
        assert!(
            lines.iter().any(|l| l.starts_with("[vllm] ")),
            "captured lines should have [vllm] prefix, got: {lines:?}"
        );
    }

    // Compose generation failure returns error before Docker commands
    //
    // When VllmBackend::start() is called with a config that causes
    // generate_compose() to fail (e.g., missing model), the error is
    // returned BEFORE any Docker commands are executed. No docker compose
    // up is invoked, and the backend state remains idle.
    #[tokio::test]
    async fn test_vllm_start_compose_failure_returns_error_before_docker() {
        use rookery_core::config::{Config, Model, Profile, VllmConfig};
        use std::collections::HashMap;

        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(compose_path.clone(), log_buffer);

        // Config with a vLLM profile that references a nonexistent model
        let config = Config {
            llama_server: PathBuf::new(),
            default_profile: "bad".into(),
            listen: "127.0.0.1:19999".parse().unwrap(),
            api_key: None,
            idle_timeout: None,
            models: HashMap::from([(
                "good_model".into(),
                Model {
                    source: "hf".into(),
                    repo: Some("test/model".into()),
                    file: None,
                    path: None,
                    estimated_vram_mb: None,
                },
            )]),
            profiles: HashMap::from([(
                "bad".into(),
                Profile {
                    sglang: None,
                    command: None,
                    model: "nonexistent".into(), // <-- references missing model
                    port: 8081,
                    llama_server: None,
                    vllm: Some(VllmConfig {
                        docker_image: "vllm/vllm-openai:latest".into(),
                        gpu_memory_utilization: 0.9,
                        max_num_seqs: None,
                        max_num_batched_tokens: None,
                        max_model_len: None,
                        quantization: None,
                        tool_call_parser: None,
                        kv_cache_dtype: None,
                        extra_args: vec![],
                    }),
                    ctx_size: 4096,
                    threads: 4,
                    threads_batch: 24,
                    batch_size: 4096,
                    ubatch_size: 1024,
                    gpu_layers: -1,
                    gpu_index: None,
                    cache_type_k: "q8_0".into(),
                    cache_type_v: "q8_0".into(),
                    flash_attention: true,
                    reasoning_budget: 0,
                    chat_template: None,
                    temp: 0.7,
                    top_p: 0.8,
                    top_k: 20,
                    min_p: 0.0,
                    aliases: vec![],
                    extra_args: vec![],
                },
            )]),
            auto_start: false,
            model_dirs: vec![],
            github_token: None,
            release_check_interval: 0,
            agents: HashMap::new(),
        };

        // start() should fail at compose generation, BEFORE any docker commands
        let result = backend.start(&config, "bad").await;
        assert!(
            result.is_err(),
            "start() should fail when compose generation fails"
        );

        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("nonexistent") || err.contains("model not found"),
            "error should relate to the missing model config, got: {err}"
        );

        // The compose file should NOT have been written (failure happened before write)
        assert!(
            !compose_path.exists(),
            "compose file should not be written when generation fails"
        );

        // Backend should remain idle — no Docker commands were executed
        assert!(
            !backend.is_running().await,
            "backend should not be running after compose generation failure"
        );
        assert!(
            backend.process_info().await.is_none(),
            "no process info should exist after compose generation failure"
        );
    }

    // spawn_log_capture sets log_task handle
    //
    // After calling spawn_log_capture, the log_task field should
    // contain a JoinHandle.
    #[tokio::test]
    async fn test_vllm_spawn_log_capture_sets_handle() {
        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(compose_path, log_buffer);

        // Before spawn, log_task should be None
        assert!(backend.log_task.lock().await.is_none());

        // Spawn log capture (will fail to connect since no container, but should set handle)
        backend.spawn_log_capture("test-container".into()).await;

        // After spawn, log_task should be Some
        assert!(
            backend.log_task.lock().await.is_some(),
            "log_task should be set after spawn_log_capture"
        );

        // Clean up: abort the task
        if let Some(handle) = backend.log_task.lock().await.take() {
            handle.abort();
        }
    }

    // start() writes compose file AND invokes docker compose up
    //
    // Calls VllmBackend::start() with a valid config. Verifies that:
    // (a) The compose file is written to the expected path.
    // (b) start() returns an error from the docker compose up step,
    //     proving docker compose up -d was actually invoked with the
    //     correct compose file path. The error comes from docker compose
    //     failing to pull/start the vLLM image (expected in test env).
    #[tokio::test]
    async fn test_vllm_start_invokes_docker_compose_up_with_compose_path() {
        use rookery_core::config::{Config, Model, Profile, VllmConfig};
        use std::collections::HashMap;

        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(compose_path.clone(), log_buffer);

        let config = Config {
            llama_server: PathBuf::new(),
            default_profile: "vllm_test".into(),
            listen: "127.0.0.1:19998".parse().unwrap(),
            api_key: None,
            idle_timeout: None,
            models: HashMap::from([(
                "test_model".into(),
                Model {
                    source: "hf".into(),
                    repo: Some("test/nonexistent-model-for-test".into()),
                    file: None,
                    path: None,
                    estimated_vram_mb: None,
                },
            )]),
            profiles: HashMap::from([(
                "vllm_test".into(),
                Profile {
                    sglang: None,
                    command: None,
                    model: "test_model".into(),
                    port: 19998,
                    llama_server: None,
                    vllm: Some(VllmConfig {
                        docker_image: "vllm/vllm-openai:nonexistent-tag-for-test".into(),
                        gpu_memory_utilization: 0.9,
                        max_num_seqs: None,
                        max_num_batched_tokens: None,
                        max_model_len: None,
                        quantization: None,
                        tool_call_parser: None,
                        kv_cache_dtype: None,
                        extra_args: vec![],
                    }),
                    ctx_size: 4096,
                    threads: 4,
                    threads_batch: 24,
                    batch_size: 4096,
                    ubatch_size: 1024,
                    gpu_layers: -1,
                    gpu_index: None,
                    cache_type_k: "q8_0".into(),
                    cache_type_v: "q8_0".into(),
                    flash_attention: true,
                    reasoning_budget: 0,
                    chat_template: None,
                    temp: 0.7,
                    top_p: 0.8,
                    top_k: 20,
                    min_p: 0.0,
                    aliases: vec![],
                    extra_args: vec![],
                },
            )]),
            auto_start: false,
            model_dirs: vec![],
            github_token: None,
            release_check_interval: 0,
            agents: HashMap::new(),
        };

        // Call start() — this should:
        // 1. Generate the compose YAML (succeeds)
        // 2. Check Docker availability (succeeds — Docker is installed)
        // 3. Write the compose file to disk (succeeds)
        // 4. Run `docker compose -f {path} up -d` (FAILS — image doesn't exist)
        let result = backend.start(&config, "vllm_test").await;

        // (a) Verify the compose file was written to the expected path
        // (this happens BEFORE docker compose up is called)
        assert!(
            compose_path.exists(),
            "compose file should be written to the expected path before docker compose up"
        );

        // Verify the written compose file is valid YAML with the correct image
        let content = std::fs::read_to_string(&compose_path).unwrap();
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&content).expect("compose file should be valid YAML");
        assert!(
            parsed["services"]["vllm"].is_mapping(),
            "compose file should have a vllm service"
        );

        // (b) Verify start() returned an error, proving docker compose up was invoked.
        // The error comes from docker compose failing to start the container
        // (image doesn't exist or can't pull), which proves the command was executed.
        assert!(
            result.is_err(),
            "start() should fail because docker compose up -d fails on nonexistent image"
        );

        let err_msg = result.unwrap_err().to_string();
        // The error should be from Docker Compose (not from compose generation or file write)
        assert!(
            err_msg.contains("Docker Compose command failed")
                || err_msg.contains("docker")
                || err_msg.contains("container"),
            "error should originate from docker compose up step, got: {err_msg}"
        );

        // Clean up: run docker compose down to remove any partial state
        let _ = backend.docker_compose_cmd(&["down"]).await;
    }

    // Log capture spawns during start and prefixes [vllm]
    //
    // Tests that spawn_log_capture() produces log lines with [vllm] prefix
    // in the LogBuffer. Uses a real docker compose file with a lightweight
    // alpine image that echoes output, verifying the full log capture
    // pipeline: docker compose logs -> LogBuffer with [vllm] prefix.
    #[tokio::test]
    async fn test_vllm_log_capture_produces_prefixed_lines_in_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("docker-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(100));

        // Write a compose file that runs a simple alpine container
        // producing stdout output. docker compose logs -f will capture it.
        let compose_yaml = r#"services:
  vllm:
    image: alpine:latest
    command: ["sh", "-c", "echo 'hello from vllm test'; echo 'second line'; sleep 1"]
"#;
        std::fs::write(&compose_path, compose_yaml).unwrap();

        let backend = VllmBackend::new(compose_path.clone(), log_buffer.clone());

        // Start the alpine container (lightweight, no GPU needed)
        let up_result = backend.docker_compose_cmd(&["up", "-d"]).await;
        if up_result.is_err() {
            // Docker might not have alpine cached — try to pull it
            let _ = tokio::process::Command::new("docker")
                .args(["pull", "alpine:latest"])
                .output()
                .await;
            if let Err(e) = backend.docker_compose_cmd(&["up", "-d"]).await {
                // Docker unavailable or can't pull — skip gracefully
                eprintln!("Skipping log capture test: docker compose up failed: {e:?}");
                return;
            }
        }

        // Spawn log capture — this is what start() calls after successful docker compose up
        backend.spawn_log_capture("test-container".into()).await;

        // Verify log_task is set (spawn_log_capture was called)
        assert!(
            backend.log_task.lock().await.is_some(),
            "log_task should be Some after spawn_log_capture"
        );

        // Wait for log lines to flow into the buffer
        // The alpine container echoes lines then sleeps briefly
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;

        // Check that log lines with [vllm] prefix appeared in the LogBuffer
        let lines = log_buffer.last_n(50);
        assert!(
            lines.iter().any(|l| l.starts_with("[vllm] ")),
            "LogBuffer should contain lines with [vllm] prefix after spawn_log_capture, got: {lines:?}"
        );

        // Verify at least one line contains our test output
        assert!(
            lines.iter().any(|l| l.contains("hello from vllm test")),
            "LogBuffer should contain our test echo output, got: {lines:?}"
        );

        // Clean up: abort log task and stop the container
        if let Some(handle) = backend.log_task.lock().await.take() {
            handle.abort();
        }
        let _ = backend.docker_compose_cmd(&["down"]).await;
    }

    // ── Backend interaction tests ( ──

    /// Helper: write an executable script to a path, syncing to disk before
    /// returning to prevent ETXTBSY when the script is immediately executed.
    fn write_test_script(path: &std::path::Path, content: &str) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f.sync_all().unwrap();
        drop(f);
        std::fs::set_permissions(path, PermissionsExt::from_mode(0o755)).unwrap();
        // Brief pause to ensure filesystem has fully released the file handle.
        // Prevents ETXTBSY on Linux when multiple test threads write scripts.
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    /// Helper: build a minimal Config for LlamaServerBackend tests.
    fn make_backend_test_config(binary: &str, port: u16) -> rookery_core::config::Config {
        use rookery_core::config::{Config, Model, Profile};
        use std::collections::HashMap;

        Config {
            llama_server: PathBuf::from(binary),
            default_profile: "test".into(),
            listen: format!("127.0.0.1:{port}").parse().unwrap(),
            api_key: None,
            idle_timeout: None,
            models: HashMap::from([(
                "test_model".into(),
                Model {
                    source: "local".into(),
                    repo: None,
                    file: None,
                    path: Some(PathBuf::from("/tmp/fake.gguf")),
                    estimated_vram_mb: None,
                },
            )]),
            profiles: HashMap::from([(
                "test".into(),
                Profile {
                    model: "test_model".into(),
                    port,
                    llama_server: None,
                    vllm: None,
                    sglang: None,
                    command: None,
                    ctx_size: 1024,
                    threads: 1,
                    threads_batch: 1,
                    batch_size: 512,
                    ubatch_size: 256,
                    gpu_layers: 0,
                    gpu_index: None,
                    cache_type_k: "f16".into(),
                    cache_type_v: "f16".into(),
                    flash_attention: false,
                    reasoning_budget: 0,
                    chat_template: None,
                    temp: 0.7,
                    top_p: 0.8,
                    top_k: 20,
                    min_p: 0.0,
                    aliases: vec![],
                    extra_args: vec![],
                },
            )]),
            auto_start: false,
            model_dirs: vec![],
            github_token: None,
            release_check_interval: 0,
            agents: HashMap::new(),
        }
    }

    // LlamaServerBackend start + health check succeeds with mock server
    //
    // Tests the full start+health interaction: LlamaServerBackend::start() spawns
    // a process, then wait_for_health() confirms the mock server is responding.
    // Verifies BackendInfo has correct fields after health check passes.
    #[tokio::test]
    async fn test_llama_backend_start_then_health_succeeds_with_mock() {
        use crate::test_utils::MockLlamaServer;

        // Start a mock server to handle health checks
        let mock = MockLlamaServer::start().await;
        let port = mock.port();

        // Create a sleep script as the "binary" to spawn
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("fake_server.sh");
        write_test_script(&script_path, "#!/bin/sh\nsleep 300\n");

        let config = make_backend_test_config(script_path.to_str().unwrap(), port);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        // start() spawns the process and returns BackendInfo
        let info = backend
            .start(&config, "test")
            .await
            .expect("start should succeed");

        // Verify BackendInfo fields
        assert!(
            info.pid.is_some(),
            "pid should be set for llama-server backend"
        );
        assert!(info.pid.unwrap() > 0, "pid should be positive");
        assert_eq!(info.port, port);
        assert_eq!(info.profile, "test");
        assert_eq!(info.backend_type, BackendType::LlamaServer);
        assert_eq!(info.container_id, None, "llama-server has no container_id");
        assert!(
            !info.command_line.is_empty(),
            "command_line should be populated"
        );

        // Now perform the health check against the mock server
        // This simulates what the daemon does after backend.start()
        let health_result = health::wait_for_health(port, std::time::Duration::from_secs(5)).await;
        assert!(
            health_result.is_ok(),
            "health check should pass against mock server: {:?}",
            health_result.err()
        );

        // Backend should still be running after health check
        assert!(
            backend.is_running().await,
            "should be running after health passes"
        );

        // to_server_state should reflect Running
        let state = backend.to_server_state().await;
        match state {
            ServerState::Running {
                profile, port: p, ..
            } => {
                assert_eq!(profile, "test");
                assert_eq!(p, port);
            }
            other => panic!("expected Running state, got: {other:?}"),
        }

        // Clean up
        backend.stop().await.unwrap();
        mock.shutdown().await;
    }

    // LlamaServerBackend start with failing health — error, process cleaned up
    //
    // When the health check fails after start(), the process should be
    // cleaned up (stopped). This tests the failure path of the start+health
    // interaction that the daemon performs.
    #[tokio::test]
    async fn test_llama_backend_start_failing_health_cleans_up_process() {
        // Get a free port with NO server listening — health check will fail
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener); // Release port — nothing listening

        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("fake_server.sh");
        write_test_script(&script_path, "#!/bin/sh\nsleep 300\n");

        let config = make_backend_test_config(script_path.to_str().unwrap(), port);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        // start() spawns the process (succeeds)
        let info = backend
            .start(&config, "test")
            .await
            .expect("start should succeed — it just spawns the process");

        assert!(info.pid.is_some());
        assert!(
            backend.is_running().await,
            "process should be running right after start"
        );

        // Health check with a short timeout — no server is listening, so it fails
        let health_result =
            health::wait_for_health(port, std::time::Duration::from_millis(500)).await;
        assert!(
            health_result.is_err(),
            "health check should fail on port with no server"
        );

        // Simulate daemon behavior: on health failure, stop the process
        let stop_result = backend.stop().await;
        assert!(
            stop_result.is_ok(),
            "stop should succeed after health failure"
        );

        // Process should be cleaned up
        assert!(
            !backend.is_running().await,
            "process should be stopped after health failure cleanup"
        );
        assert!(
            backend.process_info().await.is_none(),
            "process_info should be None after cleanup"
        );
    }

    // Swap drain lifecycle — LlamaServerBackend
    //
    // Tests the full drain lifecycle during swap: start backend, set draining,
    // verify state, clear draining, verify state. Also checks that
    // to_server_state() still works correctly while draining.
    #[tokio::test]
    async fn test_swap_drain_lifecycle_llama_server_backend() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = LlamaServerBackend::new(log_buffer);

        // Adopt a live PID to simulate a running backend
        let info = BackendInfo {
            start_ticks: None,
            pid: Some(std::process::id()),
            container_id: None,
            port: 8081,
            profile: "active_profile".into(),
            started_at: Utc::now(),
            backend_type: BackendType::LlamaServer,
            command_line: vec!["llama-server".into()],
            exe_path: Some(PathBuf::from("/usr/bin/llama-server")),
        };
        backend.adopt(info).await.unwrap();
        assert!(backend.is_running().await, "should be running after adopt");

        // Phase 1: Not draining initially
        assert!(!backend.is_draining(), "should not be draining initially");

        // Phase 2: Enter drain mode (swap initiated)
        backend.set_draining(true);
        assert!(
            backend.is_draining(),
            "should be draining after set_draining(true)"
        );

        // While draining, backend should still report as running
        assert!(
            backend.is_running().await,
            "should still be running while draining"
        );

        // to_server_state should still return Running during drain
        let state = backend.to_server_state().await;
        assert!(
            matches!(state, ServerState::Running { .. }),
            "should be Running while draining, got: {state:?}"
        );

        // Phase 3: Exit drain mode (swap completed or cancelled)
        backend.set_draining(false);
        assert!(
            !backend.is_draining(),
            "should not be draining after set_draining(false)"
        );

        // Still running
        assert!(
            backend.is_running().await,
            "should still be running after drain cleared"
        );
    }

    // Swap drain lifecycle — VllmBackend
    //
    // Same lifecycle test for VllmBackend. Since VllmBackend uses AtomicBool
    // for draining (independent of container state), this verifies the drain
    // flag works correctly without requiring a running container.
    #[test]
    fn test_swap_drain_lifecycle_vllm_backend() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let backend = VllmBackend::new(PathBuf::from("/tmp/test-compose.yml"), log_buffer);

        // Phase 1: Not draining initially
        assert!(!backend.is_draining(), "should not be draining initially");

        // Phase 2: Enter drain mode
        backend.set_draining(true);
        assert!(
            backend.is_draining(),
            "should be draining after set_draining(true)"
        );

        // Phase 3: Exit drain mode
        backend.set_draining(false);
        assert!(
            !backend.is_draining(),
            "should not be draining after set_draining(false)"
        );

        // Phase 4: Can re-enter drain mode (e.g., another swap)
        backend.set_draining(true);
        assert!(backend.is_draining(), "should be draining again");
        backend.set_draining(false);
        assert!(!backend.is_draining(), "should exit drain mode again");
    }

    // Backend replacement during swap
    //
    // During a swap, the old backend is draining while a new backend is
    // created fresh. This test verifies that the new backend starts with
    // a clean state (not draining, not running), while the old one remains
    // draining. Tests both LlamaServerBackend and VllmBackend.
    #[tokio::test]
    async fn test_backend_replacement_during_swap_old_draining_new_fresh() {
        let log_buffer = Arc::new(LogBuffer::new(100));

        // Old LlamaServerBackend — simulate draining state during swap
        let old_backend = LlamaServerBackend::new(log_buffer.clone());
        old_backend.set_draining(true);
        assert!(old_backend.is_draining(), "old backend should be draining");

        // New backend created for the new profile — should be completely fresh
        let new_backend = LlamaServerBackend::new(log_buffer.clone());
        assert!(
            !new_backend.is_draining(),
            "new backend should NOT be draining — it was just created"
        );
        assert!(
            !new_backend.is_running().await,
            "new backend should NOT be running — it hasn't been started yet"
        );
        assert!(
            new_backend.process_info().await.is_none(),
            "new backend should have no process_info"
        );
        let state = new_backend.to_server_state().await;
        assert!(
            matches!(state, ServerState::Stopped),
            "new backend should report Stopped"
        );

        // Old backend is still draining (state is independent)
        assert!(
            old_backend.is_draining(),
            "old backend should still be draining"
        );

        // Also test with VllmBackend
        let old_vllm = VllmBackend::new(PathBuf::from("/tmp/old.yml"), log_buffer.clone());
        old_vllm.set_draining(true);
        assert!(
            old_vllm.is_draining(),
            "old vllm backend should be draining"
        );

        let new_vllm = VllmBackend::new(PathBuf::from("/tmp/new.yml"), log_buffer);
        assert!(
            !new_vllm.is_draining(),
            "new vllm backend should NOT be draining"
        );
        assert!(
            !new_vllm.is_running().await,
            "new vllm backend should NOT be running"
        );

        // Old vllm still draining
        assert!(
            old_vllm.is_draining(),
            "old vllm backend should still be draining"
        );
    }

    // Backend error channel propagates CUDA errors
    //
    // Tests that CUDA errors detected in the backend's process stderr
    // propagate to the daemon-level error notifier. Uses a script that
    // outputs a CUDA error line to stderr.
    #[tokio::test]
    async fn test_llama_backend_error_channel_propagates_cuda_errors() {
        // Create a script that outputs a CUDA error to stderr, then sleeps
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("cuda_error_server.sh");
        write_test_script(
            &script_path,
            "#!/bin/sh\necho 'CUDA error: out of memory' >&2\nsleep 300\n",
        );

        // Use port 0 — we don't care about health, just stderr capture
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let config = make_backend_test_config(script_path.to_str().unwrap(), port);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let (error_tx, mut error_rx) = watch::channel(None);
        let backend = LlamaServerBackend::new_with_error_notifier(log_buffer, Some(error_tx));

        assert!(error_rx.borrow().is_none(), "no error before start");

        // Start the backend — the script will output a CUDA error to stderr
        let info = backend
            .start(&config, "test")
            .await
            .expect("start should succeed");
        assert!(info.pid.is_some());

        // Wait for the CUDA error to be detected (stderr capture is async)
        let detected = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            error_rx.wait_for(|val| val.is_some()),
        )
        .await;

        assert!(
            detected.is_ok(),
            "CUDA error should be detected within timeout"
        );
        drop(detected);
        let event = error_rx.borrow().clone().expect("error event recorded");
        assert_eq!(event.backend_type, BackendType::LlamaServer);
        assert_eq!(event.pid, info.pid);

        // Clean up
        backend.stop().await.unwrap();
    }

    // === create_backend with full Config
    //
    // Tests that create_backend() returns the correct backend type for
    // profiles from a more complete Config, and that each backend starts
    // with clean initial state.
    #[test]
    fn test_create_backend_factory_returns_correct_types_with_clean_state() {
        use rookery_core::config::{Profile, VllmConfig};

        let log_buffer = Arc::new(LogBuffer::new(100));

        // LlamaServer profile
        let llama_profile = Profile {
            model: "test".into(),
            port: 8081,
            llama_server: None,
            vllm: None,
            sglang: None,
            command: None,
            ctx_size: 4096,
            threads: 4,
            threads_batch: 24,
            batch_size: 4096,
            ubatch_size: 1024,
            gpu_layers: -1,
            gpu_index: None,
            cache_type_k: "q8_0".into(),
            cache_type_v: "q8_0".into(),
            flash_attention: true,
            reasoning_budget: 0,
            chat_template: None,
            temp: 0.7,
            top_p: 0.8,
            top_k: 20,
            min_p: 0.0,
            aliases: vec![],
            extra_args: vec![],
        };

        let llama_backend = create_backend(&llama_profile, log_buffer.clone())
            .expect("should create llama-server backend");

        // Verify initial clean state
        assert!(
            !llama_backend.is_draining(),
            "llama backend should not be draining initially"
        );

        // VllmBackend profile
        let vllm_profile = Profile {
            sglang: None,
            command: None,
            model: "test".into(),
            port: 8082,
            llama_server: None,
            vllm: Some(VllmConfig {
                docker_image: "vllm/vllm-openai:latest".into(),
                gpu_memory_utilization: 0.9,
                max_num_seqs: Some(16),
                max_num_batched_tokens: Some(4096),
                max_model_len: Some(8192),
                quantization: Some("awq".into()),
                tool_call_parser: Some("hermes".into()),
                kv_cache_dtype: Some("fp8".into()),
                extra_args: vec!["--enforce-eager".into()],
            }),
            ctx_size: 4096,
            threads: 4,
            threads_batch: 24,
            batch_size: 4096,
            ubatch_size: 1024,
            gpu_layers: -1,
            gpu_index: None,
            cache_type_k: "q8_0".into(),
            cache_type_v: "q8_0".into(),
            flash_attention: true,
            reasoning_budget: 0,
            chat_template: None,
            temp: 0.7,
            top_p: 0.8,
            top_k: 20,
            min_p: 0.0,
            aliases: vec![],
            extra_args: vec![],
        };

        let vllm_backend =
            create_backend(&vllm_profile, log_buffer).expect("should create vLLM backend");

        // Verify initial clean state
        assert!(
            !vllm_backend.is_draining(),
            "vllm backend should not be draining initially"
        );
    }

    // ── Integration tests (env-gated behind ROOKERY_INTEGRATION=1) ────
    //
    // These tests perform real Docker operations and require:
    // - Docker daemon running
    // - NVIDIA Container Toolkit installed (nvidia-docker runtime)
    // - A vLLM Docker image available (pulled beforehand)
    //
    // Run with: ROOKERY_INTEGRATION=1 cargo test --workspace
    // Without the env var, all integration tests are skipped gracefully.

    /// Check if integration tests should run. Returns true only when
    /// ROOKERY_INTEGRATION=1 is set in the environment.
    fn integration_enabled() -> bool {
        std::env::var("ROOKERY_INTEGRATION")
            .map(|v| v == "1")
            .unwrap_or(false)
    }

    /// Build a test Config + Profile for vLLM integration tests.
    ///
    /// Uses a lightweight vLLM image and a small model to minimize
    /// resource requirements. Each test should pass a unique port to
    /// avoid conflicts when tests run in parallel.
    fn integration_test_config(
        _compose_path: &std::path::Path,
        port: u16,
    ) -> (
        rookery_core::config::Config,
        String, // profile name
    ) {
        use rookery_core::config::{Config, Model, Profile, VllmConfig};
        use std::collections::HashMap;

        // Use the standard vLLM OpenAI image — the actual image used must
        // be pre-pulled in the test environment. We use a small model
        // (facebook/opt-125m) that fits in minimal GPU memory.
        let listen_addr = format!("127.0.0.1:{port}");
        let config = Config {
            llama_server: PathBuf::new(),
            default_profile: "integration_vllm".into(),
            listen: listen_addr.parse().unwrap(),
            api_key: None,
            idle_timeout: None,
            models: HashMap::from([(
                "opt_125m".into(),
                Model {
                    source: "hf".into(),
                    repo: Some("facebook/opt-125m".into()),
                    file: None,
                    path: None,
                    estimated_vram_mb: None,
                },
            )]),
            profiles: HashMap::from([(
                "integration_vllm".into(),
                Profile {
                    sglang: None,
                    command: None,
                    model: "opt_125m".into(),
                    port,
                    llama_server: None,
                    vllm: Some(VllmConfig {
                        docker_image: "vllm/vllm-openai:latest".into(),
                        gpu_memory_utilization: 0.3,
                        max_num_seqs: Some(2),
                        max_num_batched_tokens: None,
                        max_model_len: Some(512),
                        quantization: None,
                        tool_call_parser: None,
                        kv_cache_dtype: None,
                        extra_args: vec![],
                    }),
                    ctx_size: 4096,
                    threads: 4,
                    threads_batch: 24,
                    batch_size: 4096,
                    ubatch_size: 1024,
                    gpu_layers: -1,
                    gpu_index: None,
                    cache_type_k: "q8_0".into(),
                    cache_type_v: "q8_0".into(),
                    flash_attention: true,
                    reasoning_budget: 0,
                    chat_template: None,
                    temp: 0.7,
                    top_p: 0.8,
                    top_k: 20,
                    min_p: 0.0,
                    aliases: vec![],
                    extra_args: vec![],
                },
            )]),
            auto_start: false,
            model_dirs: vec![],
            github_token: None,
            release_check_interval: 0,
            agents: HashMap::new(),
        };

        (config, "integration_vllm".to_string())
    }

    // === Integration: Start VllmBackend, verify container starts and health passes
    //
    // Start vLLM profile end-to-end.
    // Tests the full start lifecycle: compose generation → docker compose up -d →
    // health check → Running state with BackendType::Vllm and container_id.
    #[tokio::test]
    async fn test_integration_vllm_start_and_health() {
        if !integration_enabled() {
            eprintln!("SKIPPED: ROOKERY_INTEGRATION=1 not set");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(1000));
        let backend = VllmBackend::new(compose_path.clone(), log_buffer);

        let test_port: u16 = 19876;
        let (config, profile) = integration_test_config(&compose_path, test_port);

        // Start the backend — this writes compose, runs docker compose up -d,
        // polls health endpoint with exponential backoff
        let result = backend.start(&config, &profile).await;
        assert!(
            result.is_ok(),
            "vLLM start should succeed: {:?}",
            result.err()
        );

        let info = result.unwrap();

        // Verify BackendInfo fields
        assert_eq!(info.backend_type, BackendType::Vllm);
        assert!(
            info.container_id.is_some(),
            "container_id should be set after start"
        );
        assert_eq!(info.pid, None, "pid should be None for vLLM container");
        assert_eq!(info.port, test_port);
        assert_eq!(info.profile, "integration_vllm");

        // Verify is_running() returns true
        assert!(
            backend.is_running().await,
            "should be running after successful start"
        );

        // Verify process_info() returns the backend info
        let pinfo = backend.process_info().await;
        assert!(pinfo.is_some(), "process_info should be Some after start");
        let pinfo = pinfo.unwrap();
        assert_eq!(pinfo.backend_type, BackendType::Vllm);
        assert_eq!(pinfo.container_id, info.container_id);

        // Verify to_server_state() returns Running with Vllm type
        let state = backend.to_server_state().await;
        match &state {
            ServerState::Running {
                backend_type,
                container_id,
                profile: p,
                port,
                ..
            } => {
                assert_eq!(*backend_type, BackendType::Vllm);
                assert!(container_id.is_some());
                assert_eq!(p, "integration_vllm");
                assert_eq!(*port, test_port);
            }
            other => panic!("expected Running state, got: {other:?}"),
        }

        // Verify compose file was written
        assert!(compose_path.exists(), "compose file should exist");

        // Clean up: stop the container
        backend.stop().await.expect("stop should succeed");
    }

    // === Integration: Stop VllmBackend, verify container is removed
    //
    // Graceful shutdown cleans up vLLM container.
    // Tests that after stop(), the container is fully removed and state is cleared.
    #[tokio::test]
    async fn test_integration_vllm_stop_removes_container() {
        if !integration_enabled() {
            eprintln!("SKIPPED: ROOKERY_INTEGRATION=1 not set");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(1000));
        let backend = VllmBackend::new(compose_path.clone(), log_buffer);

        let (config, profile) = integration_test_config(&compose_path, 19877);

        // Start first
        let start_result = backend.start(&config, &profile).await;
        assert!(
            start_result.is_ok(),
            "start should succeed: {:?}",
            start_result.err()
        );

        let container_id = start_result.unwrap().container_id.clone();
        assert!(container_id.is_some(), "should have container_id");

        // Verify running before stop
        assert!(backend.is_running().await, "should be running before stop");

        // Stop the backend
        let stop_result = backend.stop().await;
        assert!(
            stop_result.is_ok(),
            "stop should succeed: {:?}",
            stop_result.err()
        );

        // Verify state is cleared
        assert!(
            !backend.is_running().await,
            "should not be running after stop"
        );
        assert!(
            backend.process_info().await.is_none(),
            "process_info should be None after stop"
        );
        assert!(
            backend.container_id.lock().await.is_none(),
            "container_id should be cleared after stop"
        );

        // Verify to_server_state returns Stopped
        let state = backend.to_server_state().await;
        assert!(
            matches!(state, ServerState::Stopped),
            "state should be Stopped after stop, got: {state:?}"
        );

        // Verify the container is actually removed via docker compose ps
        // (should return empty output since docker compose down was called)
        let ps_result = backend.docker_compose_cmd(&["ps", "-q"]).await;
        match ps_result {
            Ok(output) => assert!(
                output.trim().is_empty(),
                "no containers should be running after stop"
            ),
            Err(_) => {
                // docker compose ps may fail if compose project was fully cleaned up
                // — this is acceptable
            }
        }
    }

    // === Integration: is_running() returns correct state through lifecycle
    //
    // Tests that is_running() accurately reflects container state at each
    // point in the lifecycle: idle → started → stopped.
    #[tokio::test]
    async fn test_integration_vllm_is_running_lifecycle() {
        if !integration_enabled() {
            eprintln!("SKIPPED: ROOKERY_INTEGRATION=1 not set");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(1000));
        let backend = VllmBackend::new(compose_path.clone(), log_buffer);

        let (config, profile) = integration_test_config(&compose_path, 19878);

        // Phase 1: Idle — not running
        assert!(
            !backend.is_running().await,
            "should not be running when idle"
        );

        // Phase 2: After start — running
        backend
            .start(&config, &profile)
            .await
            .expect("start should succeed");
        assert!(backend.is_running().await, "should be running after start");

        // Phase 3: After stop — not running
        backend.stop().await.expect("stop should succeed");
        assert!(
            !backend.is_running().await,
            "should not be running after stop"
        );
    }

    // === Integration: Orphan adoption — start, create fresh backend, adopt, verify
    //
    // Daemon restart recovery with vLLM container.
    // Simulates the daemon restart scenario:
    // 1. Start a vLLM container
    // 2. Create a FRESH VllmBackend (simulating daemon restart)
    // 3. Adopt the running container by its container ID
    // 4. Verify is_running() returns true on the fresh backend
    // 5. Verify stop() on the adopted backend cleans up the container
    #[tokio::test]
    async fn test_integration_vllm_orphan_adoption() {
        if !integration_enabled() {
            eprintln!("SKIPPED: ROOKERY_INTEGRATION=1 not set");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("vllm-compose.yml");
        let log_buffer = Arc::new(LogBuffer::new(1000));

        let test_port: u16 = 19879;
        let (config, profile) = integration_test_config(&compose_path, test_port);

        // Phase 1: Start a container with the first backend instance
        let backend1 = VllmBackend::new(compose_path.clone(), log_buffer.clone());
        let start_info = backend1
            .start(&config, &profile)
            .await
            .expect("start should succeed");

        let container_id = start_info
            .container_id
            .clone()
            .expect("should have container_id");
        assert!(
            backend1.is_running().await,
            "backend1 should be running after start"
        );

        // Phase 2: Create a FRESH backend (simulating daemon restart)
        // The new backend knows the compose file path but has no internal state
        let backend2 = VllmBackend::new(compose_path.clone(), log_buffer.clone());
        assert!(
            !backend2.is_running().await,
            "fresh backend2 should not be running (no container_id set)"
        );

        // Phase 3: Adopt the running container by its BackendInfo
        let adopt_info = BackendInfo {
            start_ticks: None,
            pid: None,
            container_id: Some(container_id.clone()),
            port: start_info.port,
            profile: start_info.profile.clone(),
            started_at: start_info.started_at,
            backend_type: BackendType::Vllm,
            command_line: start_info.command_line.clone(),
            exe_path: None,
        };

        let adopt_result = backend2.adopt(adopt_info).await;
        assert!(
            adopt_result.is_ok(),
            "adopt should succeed for running container: {:?}",
            adopt_result.err()
        );

        // Phase 4: Verify is_running() returns true on the adopted backend
        assert!(
            backend2.is_running().await,
            "backend2 should be running after adopting a live container"
        );

        // Verify process_info matches the adopted info
        let adopted_info = backend2
            .process_info()
            .await
            .expect("should have process_info after adopt");
        assert_eq!(
            adopted_info.container_id.as_deref(),
            Some(container_id.as_str()),
            "adopted container_id should match"
        );
        assert_eq!(adopted_info.backend_type, BackendType::Vllm);
        assert_eq!(adopted_info.port, test_port);

        // Phase 5: Stop from the adopted backend — should clean up the container
        backend2
            .stop()
            .await
            .expect("stop on adopted backend should succeed");
        assert!(
            !backend2.is_running().await,
            "should not be running after stop on adopted backend"
        );

        // Verify the container is actually gone
        let ps_result = backend2.docker_compose_cmd(&["ps", "-q"]).await;
        match ps_result {
            Ok(output) => assert!(
                output.trim().is_empty(),
                "container should be removed after stop"
            ),
            Err(_) => {
                // Acceptable — compose project fully cleaned up
            }
        }
    }
}

#[cfg(test)]
mod sglang_tests {
    use super::*;
    use rookery_core::config::SglangConfig;
    use std::collections::HashMap;

    /// Profile has no Default impl, and adding one to the public API just for
    /// tests would be a wider change than this needs.
    fn bare_profile() -> Profile {
        Profile {
            model: "qwen38".into(),
            port: 30000,
            llama_server: None,
            vllm: None,
            sglang: None,
            command: None,
            ctx_size: 4096,
            threads: 4,
            threads_batch: 24,
            batch_size: 4096,
            ubatch_size: 1024,
            gpu_layers: -1,
            gpu_index: None,
            cache_type_k: "q8_0".into(),
            cache_type_v: "q8_0".into(),
            flash_attention: true,
            reasoning_budget: 0,
            chat_template: None,
            temp: 0.7,
            top_p: 0.8,
            top_k: 20,
            min_p: 0.0,
            aliases: vec![],
            extra_args: vec![],
        }
    }

    fn sglang_profile() -> Profile {
        let mut p = bare_profile();
        p.sglang = Some(SglangConfig {
            docker_image: "lmsysorg/sglang:dev-cu12".into(),
            model_path: "QUASAR-QAT/Qwen3.8-27B-QUASAR-NVFP4".into(),
            served_model_name: Some("qwen3.8-27b".into()),
            speculative_algorithm: Some("DFLASH".into()),
            draft_model_path: Some("incoai/Qwen3.8-27B-DFlash2".into()),
            speculative_num_draft_tokens: Some(8),
            mem_fraction_static: Some(0.93),
            context_length: Some(131072),
            max_mamba_cache_size: Some(4),
            mamba_ssm_dtype: Some("bfloat16".into()),
            mamba_radix_cache_strategy: Some("extra_buffer_lazy".into()),
            kv_cache_dtype: Some("fp8_e4m3".into()),
            chunked_prefill_size: Some(1024),
            cuda_graph_max_bs: Some(1),
            cuda_graph_backend_prefill: Some("disabled".into()),
            max_running_requests: Some(1),
            attention_backend: Some("flashinfer".into()),
            reasoning_parser: Some("qwen3".into()),
            tool_call_parser: Some("qwen3_coder".into()),
            language_model_only: true,
            trust_remote_code: true,
            enable_metrics: true,
            hf_cache: Some("/models/cache".into()),
            shm_size: "16g".into(),
            env: HashMap::new(),
            extra_args: vec![],
        });
        p
    }

    /// The JSON override must survive as ONE argv element with its inner double
    /// quotes intact. Routing it through a shell strips them, SGLang receives
    /// `{language_model_only:true}` and dies in json.loads. Observed for real.
    #[test]
    fn json_model_override_is_one_intact_argv_element() {
        let argv = SglangBackend::build_docker_argv("qwen38_sglang", &sglang_profile()).unwrap();
        let i = argv
            .iter()
            .position(|a| a == "--json-model-override-args")
            .expect("override flag must be emitted when language_model_only is set");
        let val = &argv[i + 1];
        assert_eq!(
            val, r#"{"language_model_only":true}"#,
            "override value must be a single element with quotes intact, got {val:?}"
        );
        assert!(val.contains('"'), "inner double quotes were stripped");
    }

    #[test]
    fn omits_override_when_vision_kept() {
        let mut p = sglang_profile();
        p.sglang.as_mut().unwrap().language_model_only = false;
        let argv = SglangBackend::build_docker_argv("p", &p).unwrap();
        assert!(!argv.iter().any(|a| a == "--json-model-override-args"));
    }

    /// Enabling post-capture KV sizing re-sizes the pool from memory measured
    /// *after* graph capture, when almost nothing remains: measured 137,735 ->
    /// 1,560 usable tokens. Default it off, but let an operator override.
    #[test]
    fn post_capture_kv_sizing_defaults_off_and_is_overridable() {
        let argv = SglangBackend::build_docker_argv("p", &sglang_profile()).unwrap();
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "-e" && w[1] == "SGLANG_ENABLE_POST_CAPTURE_KV_SIZING=0"),
            "must default the post-capture KV sizing env var to 0"
        );

        let mut p = sglang_profile();
        p.sglang
            .as_mut()
            .unwrap()
            .env
            .insert("SGLANG_ENABLE_POST_CAPTURE_KV_SIZING".into(), "1".into());
        let argv = SglangBackend::build_docker_argv("p", &p).unwrap();
        assert!(
            !argv
                .windows(2)
                .any(|w| w[0] == "-e" && w[1] == "SGLANG_ENABLE_POST_CAPTURE_KV_SIZING=0"),
            "an explicit operator override must not be shadowed by the default"
        );
    }

    #[test]
    fn argv_carries_the_measured_working_flags() {
        let argv = SglangBackend::build_docker_argv("qwen38_sglang", &sglang_profile()).unwrap();
        let joined = argv.join(" ");
        assert!(joined.contains("--enable-metrics"));
        for expected in [
            "--speculative-algorithm DFLASH",
            "--speculative-num-draft-tokens 8",
            "--mem-fraction-static 0.93",
            "--context-length 131072",
            "--max-mamba-cache-size 4",
            "--cuda-graph-backend-prefill disabled",
            "--chunked-prefill-size 1024",
            "--attention-backend flashinfer",
        ] {
            assert!(joined.contains(expected), "argv missing {expected:?}");
        }
        assert_eq!(argv[0], "run");
        // A crashed container must survive so its logs can be read; cleanup is
        // remove_stale_container()'s job on the next start, not --rm's on exit.
        assert!(
            !argv.contains(&"--rm".to_string()),
            "--rm destroys the logs of a container that died on its own"
        );
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "-p" && w[1] == "30000:30000")
        );
        // container name is derived from the profile, not the model
        assert!(argv.contains(&"rookery-sglang-qwen38_sglang".to_string()));
    }

    #[test]
    fn errors_without_sglang_subtable() {
        let p = bare_profile();
        assert!(SglangBackend::build_docker_argv("p", &p).is_err());
    }

    #[test]
    fn sglang_profile_selects_sglang_backend() {
        assert_eq!(sglang_profile().backend_type(), BackendType::Sglang);
        assert!(sglang_profile().llama_server_config().is_none());
    }

    /// SGLang cold start is 60-90 s (weight load + graph capture). Inheriting a
    /// llama-server-tuned timeout would declare a healthy server dead.
    #[test]
    fn health_timeout_covers_cold_start() {
        assert!(
            SGLANG_HEALTH_TIMEOUT >= std::time::Duration::from_secs(300),
            "SGLang needs a generous readiness budget, got {SGLANG_HEALTH_TIMEOUT:?}"
        );
    }

    #[test]
    fn sglang_backend_is_object_safe() {
        let lb = Arc::new(LogBuffer::new(16));
        let _b: Box<dyn InferenceBackend> = Box::new(SglangBackend::new(lb));
    }

    /// Signals when the supervisor future is dropped, which is what `abort`
    /// does to a task parked on a pending future.
    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// A first-run `docker run` supervisor must not outlive a stop(): the field
    /// has to be taken (cleared) and the task aborted. Docker itself may be
    /// absent — the abort happens before the engine is touched either way.
    #[tokio::test]
    async fn stop_aborts_and_clears_run_task() {
        let backend = SglangBackend::new(Arc::new(LogBuffer::new(16)));

        let dropped = Arc::new(AtomicBool::new(false));
        // Capture the guard itself, not a value created inside the async body:
        // a task aborted before its first poll never runs the body, but always
        // drops its captured state.
        let guard = DropFlag(dropped.clone());
        let handle = tokio::spawn(async move {
            let _flag = guard;
            std::future::pending::<()>().await;
        });
        *backend.run_task.lock().await = Some(handle);
        // stop() is a no-op without a container identity, so model one.
        *backend.container_name.lock().await = Some("rookery-sglang-test".into());
        *backend.container_id.lock().await = Some("deadbeef".into());

        // Bound the docker call so a wedged engine cannot hang the test; the
        // run_task must already be cleared before that call is reached.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), backend.stop()).await;

        assert!(
            backend.run_task.lock().await.is_none(),
            "stop() must take (clear) the run_task field"
        );

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !dropped.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "stop() must abort the docker run supervisor"
        );
    }

    /// A start abandoned before the container was found leaves a run_task and no
    /// container id. stop() must still abort the `docker run` client, or it can
    /// create a container after the stop returned.
    #[tokio::test]
    async fn stop_aborts_run_task_without_a_container() {
        let backend = SglangBackend::new(Arc::new(LogBuffer::new(16)));
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = DropFlag(dropped.clone());
        let handle = tokio::spawn(async move {
            let _flag = guard;
            std::future::pending::<()>().await;
        });
        *backend.run_task.lock().await = Some(handle);

        backend.stop().await.unwrap();

        assert!(backend.run_task.lock().await.is_none());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !dropped.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "stop() must abort the docker run supervisor even with no container name"
        );
    }

    /// A container that disappears during startup must fail the wait almost
    /// immediately, not after the full multi-minute health budget.
    #[tokio::test]
    async fn liveness_probe_fails_fast_when_container_is_gone() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener); // nothing will ever answer health here

        let started = std::time::Instant::now();
        let outcome = wait_for_health_or_liveness(
            port,
            std::time::Duration::from_secs(300),
            std::time::Duration::from_millis(10),
            || async { false },
        )
        .await;

        assert!(
            matches!(outcome, HealthWait::ContainerGone),
            "expected ContainerGone, got {outcome:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a dead container must not burn the health budget, took {:?}",
            started.elapsed()
        );
    }

    /// A live container keeps the normal health budget; the probe must not
    /// shortcut a slow but legitimate cold start.
    #[tokio::test]
    async fn liveness_probe_keeps_waiting_while_container_is_alive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let outcome = wait_for_health_or_liveness(
            port,
            std::time::Duration::from_millis(300),
            std::time::Duration::from_millis(10),
            || async { true },
        )
        .await;

        assert!(
            matches!(outcome, HealthWait::TimedOut(_)),
            "an alive container waits out the health budget, got {outcome:?}"
        );
    }

    /// One "not running" answer may be a docker CLI hiccup; a probe that
    /// recovers on the next tick must not tear down the start.
    #[tokio::test]
    async fn liveness_probe_survives_one_false_then_true() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let calls = std::sync::atomic::AtomicU32::new(0);
        let outcome = wait_for_health_or_liveness(
            port,
            std::time::Duration::from_millis(300),
            std::time::Duration::from_millis(10),
            || {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move { n % 2 == 1 } // false, true, false, true, ...
            },
        )
        .await;

        assert!(
            matches!(outcome, HealthWait::TimedOut(_)),
            "isolated misses must not report ContainerGone, got {outcome:?}"
        );
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 4);
    }

    /// Two consecutive "not running" answers mean the container really exited.
    #[tokio::test]
    async fn liveness_probe_fails_after_two_consecutive_false() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let calls = std::sync::atomic::AtomicU32::new(0);
        let outcome = wait_for_health_or_liveness(
            port,
            std::time::Duration::from_secs(300),
            std::time::Duration::from_millis(10),
            || {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move { n == 0 } // true, then false forever
            },
        )
        .await;

        assert!(
            matches!(outcome, HealthWait::ContainerGone),
            "expected ContainerGone, got {outcome:?}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// A probe that never returns (wedged dockerd) must not stall the wait
    /// past its health timeout.
    #[tokio::test]
    async fn liveness_probe_hang_does_not_defeat_health_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            wait_for_health_or_liveness(
                port,
                std::time::Duration::from_millis(300),
                std::time::Duration::from_millis(50),
                std::future::pending::<bool>,
            ),
        )
        .await
        .expect("a hung liveness probe must not hang the health wait");

        assert!(
            matches!(outcome, HealthWait::TimedOut(_)),
            "expected TimedOut, got {outcome:?}"
        );
    }

    /// And a healthy endpoint still wins while the probe passes.
    #[tokio::test]
    async fn liveness_probe_reports_healthy() {
        use crate::test_utils::MockLlamaServer;

        let mock = MockLlamaServer::start().await;
        let outcome = wait_for_health_or_liveness(
            mock.port(),
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(10),
            || async { true },
        )
        .await;
        mock.shutdown().await;

        assert!(matches!(outcome, HealthWait::Healthy), "got {outcome:?}");
    }
}

#[cfg(test)]
mod command_tests {
    use super::*;
    use crate::test_utils::MockLlamaServer;
    use std::os::unix::fs::PermissionsExt;

    /// A config whose only profile runs `script`. The script stands in for the
    /// server process; a mock HTTP server on `port` stands in for its API.
    fn config_for(script: &std::path::Path, port: u16, startup_timeout_secs: u64) -> Config {
        toml::from_str(&format!(
            "default_profile = \"native\"\n[profiles.native]\nport = {port}\n\
             [profiles.native.command]\nargv = [\"{}\"]\n\
             startup_timeout_secs = {startup_timeout_secs}\n",
            script.display()
        ))
        .unwrap()
    }

    fn script(dir: &tempfile::TempDir, body: &str) -> PathBuf {
        use std::io::Write;
        let path = dir.path().join("serve.sh");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
            .unwrap();
        f.sync_all().unwrap();
        drop(f);
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        // Same ETXTBSY guard as process.rs's write_test_script.
        std::thread::sleep(std::time::Duration::from_millis(10));
        path
    }

    fn backend() -> CommandBackend {
        CommandBackend::new_with_error_notifier(Arc::new(LogBuffer::new(100)), None)
    }

    #[tokio::test]
    async fn test_command_backend_starts_once_healthy() {
        let dir = tempfile::tempdir().unwrap();
        let server = MockLlamaServer::start().await;
        let config = config_for(&script(&dir, "exec sleep 300"), server.port(), 5);
        let b = backend();

        let info = b.start(&config, "native").await.expect("start");
        assert_eq!(info.backend_type, BackendType::Command);
        assert!(info.pid.is_some());
        assert!(matches!(
            b.to_server_state().await,
            ServerState::Running {
                backend_type: BackendType::Command,
                ..
            }
        ));

        b.stop().await.unwrap();
        assert!(!b.is_running().await);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn test_command_backend_fails_fast_when_process_exits() {
        let dir = tempfile::tempdir().unwrap();
        // Nothing listens on this port, so only the exit can end the wait.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let config = config_for(&script(&dir, "exit 1"), port, 60);

        let started = std::time::Instant::now();
        let err = backend().start(&config, "native").await.unwrap_err();
        assert!(err.to_string().contains("exited"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[tokio::test]
    async fn test_command_backend_stops_process_on_health_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let config = config_for(&script(&dir, "exec sleep 300"), port, 1);
        let b = backend();

        assert!(b.start(&config, "native").await.is_err());
        assert!(
            !b.is_running().await,
            "an unhealthy start must not leave the process running"
        );
    }
}
