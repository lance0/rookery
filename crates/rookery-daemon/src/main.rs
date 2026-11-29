mod app_state;
mod auth;
pub mod canary;
mod metrics;
mod routes;
mod sse;
#[cfg(test)]
pub mod test_utils;

use app_state::AppState;
use axum::Router;
use axum::middleware;
use axum::routing::{get, post, put};
use rookery_core::config::Config;
use rookery_core::state::{AgentPersistence, ServerState, StatePersistence};
use rookery_engine::agent::AgentManager;
use rookery_engine::backend::{self, BackendInfo, InferenceBackend};
use rookery_engine::gpu::GpuMonitor;
use rookery_engine::logs::LogBuffer;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use tokio::sync::{Mutex, RwLock, broadcast, watch};

/// How long shutdown waits for `op_lock` before tearing down anyway.
///
/// Must stay well inside `TimeoutStopSec=90` (rookery.service.in). A worst-case
/// swap holds `op_lock` for 5s drain + 10s stop + start + a 120s health wait, so
/// waiting it out would earn a SIGKILL — which skips `stop_all()` and the backend
/// stop entirely, orphaning *more* than the race it was meant to fix.
///
/// The 90s service budget is: this wait (20s) + one concurrent agent stop (the
/// per-agent grace period, 30s by default) + the backend mutex wait (20s) +
/// backend stop (~12s) with margin. Raise only alongside `TimeoutStopSec`.
const SHUTDOWN_OP_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// How long shutdown waits for the backend mutex before skipping the stop.
///
/// `backend.stop()` used to be reached through an unbounded `lock().await`, so a
/// start, swap, or canary that held the mutex could keep systemd waiting until
/// `TimeoutStopSec` and then SIGKILL the daemon — orphaning the very process the
/// stop was meant to reap.
const SHUTDOWN_BACKEND_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Total wall-clock budget for teardown, kept under `TimeoutStopSec=90`.
///
/// A backstop, not the expected path: the individual waits above sum to ~82s in
/// the worst default configuration, and the systemd kill at 90s skips the final
/// `Stopped` persist if we overrun. A larger per-agent `stop_timeout_secs` can
/// legitimately trip this — that is what it is for.
const SHUTDOWN_CLEANUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(85);

/// How long the final `Stopped` state write may take after the cleanup budget.
const SHUTDOWN_STATE_PERSIST_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Resolve once a shutdown signal has been observed on the watch channel.
///
/// The signal handler is registered at the top of `main` and flips this channel,
/// so startup work can race it with `select!` and the final wait observes the
/// same signal without installing a second handler.
async fn shutdown_requested(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            // The sender lives for the whole process; treat a dropped channel as
            // a shutdown request rather than waiting forever.
            return;
        }
    }
}

/// Stop the backend without risking an unbounded wait on its mutex.
///
/// Returns true only if `stop()` ran and succeeded.
async fn stop_backend_bounded(backend: &Mutex<Box<dyn InferenceBackend>>) -> bool {
    match tokio::time::timeout(SHUTDOWN_BACKEND_LOCK_WAIT, backend.lock()).await {
        Ok(guard) => match guard.stop().await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(error = %e, "failed to stop backend during shutdown");
                false
            }
        },
        Err(_) => {
            tracing::warn!(
                timeout_secs = SHUTDOWN_BACKEND_LOCK_WAIT.as_secs(),
                "backend mutex still held at shutdown — skipping backend stop; \
                 an orphaned backend process is possible"
            );
            false
        }
    }
}

/// Tear down everything startup may have spawned, inside a bounded budget.
///
/// Shared by the normal signal path and by a shutdown that arrives during
/// auto-start (where the backend may be mid-spawn and agents may not all be up).
async fn shutdown_cleanup(state: &AppState) {
    // Set the flag first so in-flight start/swap handlers and the watchdog stop
    // spawning children while the teardown below runs.
    state.agent_manager.begin_shutdown();

    let mut backend_stopped = false;
    let teardown = async {
        // Serialize with any in-flight start/stop/swap. Aborting axum does NOT
        // cancel already-spawned per-connection handlers, so a swap can still be
        // running here.
        let _op_guard = acquire_shutdown_op_lock(&state.op_lock).await;

        tracing::info!("shutting down — stopping agents and server");
        state.agent_manager.stop_all().await;
        state.agent_manager.set_dependency_bounce_suppressed(false);
        backend_stopped = stop_backend_bounded(&state.backend).await;
    };

    if tokio::time::timeout(SHUTDOWN_CLEANUP_BUDGET, teardown)
        .await
        .is_err()
    {
        tracing::warn!(
            budget_secs = SHUTDOWN_CLEANUP_BUDGET.as_secs(),
            "shutdown cleanup exceeded its budget — exiting anyway to stay inside \
             TimeoutStopSec; a child process may need reaping on next start"
        );
    }

    // Persist `Stopped` only when the backend stop actually succeeded. If it was
    // skipped, cut off by the budget, or failed, the server may still be running:
    // a false `Stopped` makes the next boot ignore it (a container is then never
    // reaped), while a stale `Running` is checked by boot reconcile and the canary.
    if !backend_stopped {
        tracing::warn!("backend stop did not complete — leaving persisted server state as is");
        return;
    }
    if tokio::time::timeout(
        SHUTDOWN_STATE_PERSIST_WAIT,
        state.set_server_state(ServerState::Stopped),
    )
    .await
    .is_err()
    {
        tracing::warn!("timed out persisting Stopped state at shutdown");
    }
}

/// Acquire `op_lock` for shutdown so we don't stop the backend out from under an
/// in-flight start/stop/swap.
///
/// `post_swap` releases `op_lock` only after `new_backend.start()`, so a shutdown
/// that races it can exit *before* the swap spawns its llama-server, leaving ~30 GB
/// of VRAM held by an unsupervised process.
///
/// Returns `None` on timeout, which falls through to the pre-fix behaviour — no
/// worse than today, and it keeps us inside the systemd stop budget.
async fn acquire_shutdown_op_lock(op_lock: &Mutex<()>) -> Option<tokio::sync::MutexGuard<'_, ()>> {
    match tokio::time::timeout(SHUTDOWN_OP_LOCK_WAIT, op_lock.lock()).await {
        Ok(guard) => Some(guard),
        Err(_) => {
            tracing::warn!(
                timeout_secs = SHUTDOWN_OP_LOCK_WAIT.as_secs(),
                "op_lock still held at shutdown (swap in flight?) — tearing down anyway to stay \
                 inside TimeoutStopSec; an orphaned llama-server is possible"
            );
            None
        }
    }
}

async fn reconciled_backend_alive(
    backend_type: rookery_core::config::BackendType,
    running_pid: u32,
    _backend: &dyn InferenceBackend,
) -> bool {
    match backend_type {
        rookery_core::config::BackendType::LlamaServer
        | rookery_core::config::BackendType::Command => {
            rookery_engine::process::is_pid_alive(running_pid)
        }
        // Container-backed backends have no host PID to probe. The backend here
        // is constructed fresh during reconciliation and does not learn its
        // container_id/container_name until adopt() runs, so is_running() can
        // only report "this instance owns nothing yet" -- it is NOT evidence
        // that the persisted container is dead. Never pre-gate on it: adopt()
        // verifies the recorded container identity, and the check_health /
        // check_inference gates that follow decide liveness.
        rookery_core::config::BackendType::Vllm | rookery_core::config::BackendType::Sglang => true,
    }
}

/// Log timestamps in local time so they line up with journald's own prefix.
///
/// journald stamps each line in local time while tracing's default timer emits
/// UTC, so every rookeryd log line carried two clocks four hours apart -- and
/// across midnight the dates disagreed too, which made correlating an incident
/// needlessly painful.
///
/// Uses chrono rather than tracing_subscriber::fmt::time::LocalTime: that one is
/// backed by the `time` crate, which refuses to read the local UTC offset from a
/// multithreaded process (soundness), and #[tokio::main] has already started the
/// runtime by the time this initializes. chrono has no such restriction.
struct LocalTimer;

impl tracing_subscriber::fmt::time::FormatTime for LocalTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        write!(
            w,
            "{}",
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.6f%:z")
        )
    }
}

#[tokio::main]
async fn main() {
    // Handle --version / -V before initializing anything
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("rookeryd {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "rookery=info".parse().unwrap()),
        )
        .with_timer(LocalTimer)
        .init();

    // Register the signal handlers before any startup work. Without this a
    // SIGTERM that landed during auto-start hit the default disposition and
    // killed the daemon outright, leaving a just-spawned backend and agents
    // unmanaged. The channel makes the signal visible to the startup steps
    // below and to the final shutdown wait.
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });

    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failed to load config: {e}");
            eprintln!("config path: {}", Config::config_path().display());
            std::process::exit(1);
        }
    };

    // Refuse to boot on a config the CLI would reject. Without this a bogus
    // default_profile silently started whichever profile HashMap iteration
    // happened to yield first.
    if let Err(e) = config.validate() {
        eprintln!("invalid config: {e}");
        eprintln!("config path: {}", Config::config_path().display());
        std::process::exit(1);
    }

    let listen = config.listen;

    // Bind before spawning anything. A port collision is an ops/config error that
    // must exit before the GPU monitor, backend, agents, or orphan reaper have
    // started any child: binding first makes that structurally impossible rather
    // than something the error path has to unwind. The socket stays bound (and
    // its backlog queues connections) until `axum::serve` takes it at the end.
    let listener = match tokio::net::TcpListener::bind(listen).await {
        Ok(listener) => listener,
        Err(e) => {
            tracing::error!(
                %listen,
                error = %e,
                "failed to bind listen address — exiting before starting any child process"
            );
            std::process::exit(1);
        }
    };

    // Remove temp files left by interrupted pulls before any download can
    // start, so a stale .part cannot be mistaken for progress. This runs after
    // the bind, so a second daemon that cannot bind exits before sweeping.
    let swept = rookery_engine::models::sweep_partials();
    if swept > 0 {
        tracing::info!(removed = swept, "swept leftover model download partials");
    }

    // Init GPU monitor (non-fatal if NVML unavailable)
    let gpu_monitor = match GpuMonitor::new() {
        Ok(m) => {
            tracing::info!("NVML initialized");
            Some(m)
        }
        Err(e) => {
            tracing::warn!(error = %e, "NVML unavailable, GPU monitoring disabled");
            None
        }
    };

    // Init log buffer
    let log_buffer = Arc::new(LogBuffer::new(10_000));
    let (cuda_error_tx, _) =
        watch::channel::<Option<rookery_engine::backend::BackendErrorEvent>>(None);

    // Init backend (defaults to LlamaServerBackend for the default profile)
    // This will be replaced during reconciliation if a different profile was running.
    let initial_backend: Box<dyn InferenceBackend> = {
        let default_profile_name = &config.default_profile;
        let profile_for_backend = if let Some(profile) = config.profiles.get(default_profile_name) {
            profile
        } else {
            config
                .profiles
                .values()
                .next()
                .unwrap_or_else(|| panic!("no profiles configured"))
        };
        match backend::create_backend_with_error_notifier(
            profile_for_backend,
            log_buffer.clone(),
            Some(cuda_error_tx.clone()),
        ) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e, "default profile backend unavailable, falling back to LlamaServerBackend");
                // Fallback: create a LlamaServerBackend as a placeholder
                Box::new(
                    rookery_engine::backend::LlamaServerBackend::new_with_error_notifier(
                        log_buffer.clone(),
                        Some(cuda_error_tx.clone()),
                    ),
                )
            }
        }
    };
    let backend: Arc<tokio::sync::Mutex<Box<dyn InferenceBackend>>> =
        Arc::new(tokio::sync::Mutex::new(initial_backend));
    let agent_manager = Arc::new(AgentManager::new(log_buffer.clone()));

    // State change broadcast channel
    let (state_tx, _) = broadcast::channel::<serde_json::Value>(64);

    // Load and reconcile persisted state
    let state_persistence = StatePersistence::new();
    // A load failure here is NOT harmless: it yields Stopped, which sets tracked_pid
    // to None, which makes the orphan reaper below treat a healthy running
    // llama-server as an orphan and SIGKILL it. Say so loudly rather than falling
    // through in silence.
    if let Err(e) = state_persistence.load() {
        tracing::error!(
            error = %e,
            path = %StatePersistence::state_path().display(),
            "failed to load persisted server state — treating as Stopped. \
             Any llama-server still running from a previous daemon will be \
             reaped as an orphan."
        );
    }
    let initial_server_state = if let Ok(prev_state) = state_persistence.load() {
        let reconciled = state_persistence.reconcile(prev_state);
        let mut final_state = reconciled.clone();
        tracing::info!(state = ?format!("{:?}", reconciled), "reconciled previous state");

        // Adopt the running process via the backend trait — but verify it's actually healthy first
        if let rookery_core::state::ServerState::Running {
            ref profile,
            pid: running_pid,
            port,
            ref since,
            ref command_line,
            ref exe_path,
            start_ticks,
            ref backend_type,
            ref container_id,
            ..
        } = reconciled
        {
            if let Some(profile_cfg) = config.profiles.get(profile) {
                match backend::create_backend_with_error_notifier(
                    profile_cfg,
                    log_buffer.clone(),
                    Some(cuda_error_tx.clone()),
                ) {
                    Ok(correct_backend) => {
                        if !reconciled_backend_alive(
                            *backend_type,
                            running_pid,
                            correct_backend.as_ref(),
                        )
                        .await
                        {
                            tracing::warn!(
                                backend_type = ?backend_type,
                                pid = running_pid,
                                container_id = ?container_id,
                                "adopted backend is no longer running, marking stopped"
                            );
                            final_state = ServerState::Stopped;
                        } else if rookery_engine::health::check_health_at(
                            port,
                            profile_cfg.health_path(),
                            std::time::Duration::from_secs(3),
                        )
                        .await
                        {
                            // Health endpoint responds — now verify inference actually works
                            if rookery_engine::health::check_inference(
                                port,
                                std::time::Duration::from_secs(10),
                            )
                            .await
                            {
                                tracing::info!(
                                    backend_type = ?backend_type,
                                    pid = running_pid,
                                    container_id = ?container_id,
                                    port,
                                    "adopted backend is healthy (inference canary passed)"
                                );

                                let adopt_info = BackendInfo {
                                    pid: match backend_type {
                                        rookery_core::config::BackendType::LlamaServer
                                        | rookery_core::config::BackendType::Command => {
                                            Some(running_pid)
                                        }
                                        // Container-backed: identity is the
                                        // container id, not a host PID.
                                        rookery_core::config::BackendType::Vllm
                                        | rookery_core::config::BackendType::Sglang => None,
                                    },
                                    container_id: container_id.clone(),
                                    port,
                                    profile: profile.clone(),
                                    started_at: *since,
                                    backend_type: *backend_type,
                                    command_line: command_line.clone(),
                                    exe_path: exe_path.clone(),
                                    start_ticks,
                                };

                                match correct_backend.adopt(adopt_info).await {
                                    Ok(()) => {
                                        // Persist the adopted identity: adopt() may
                                        // have captured start ticks (and a live exe
                                        // link) that an older state file lacked.
                                        let adopted = correct_backend.to_server_state().await;
                                        if adopted.is_running() {
                                            final_state = adopted;
                                        }
                                        *backend.lock().await = correct_backend;
                                    }
                                    Err(e) => {
                                        tracing::warn!(error = %e, "failed to adopt into backend");
                                        final_state = ServerState::Stopped;
                                    }
                                }
                            } else {
                                tracing::warn!(
                                    backend_type = ?backend_type,
                                    pid = running_pid,
                                    container_id = ?container_id,
                                    port,
                                    "adopted backend failed inference canary — marking stopped"
                                );
                                final_state = ServerState::Stopped;
                            }
                        } else {
                            tracing::warn!(
                                backend_type = ?backend_type,
                                pid = running_pid,
                                container_id = ?container_id,
                                port,
                                "adopted backend failed health check — marking stopped"
                            );
                            final_state = ServerState::Stopped;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, profile = %profile, "failed to create backend for reconciled profile");
                        final_state = ServerState::Stopped;
                    }
                }
            } else {
                tracing::warn!(profile = %profile, "reconciled profile missing from config, marking stopped");
                final_state = ServerState::Stopped;
            }
        }

        let _ = state_persistence.save(&final_state);
        final_state
    } else {
        ServerState::Stopped
    };
    let tracked_pid = initial_server_state.pid();

    // Kill orphan llama-server processes hogging VRAM
    if let Some(ref monitor) = gpu_monitor {
        let orphans = monitor.find_orphan_llama_servers(tracked_pid);
        for orphan in &orphans {
            tracing::warn!(
                pid = orphan.pid,
                vram_mb = orphan.vram_mb,
                "killing orphan llama-server ({}MB VRAM)",
                orphan.vram_mb
            );
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(orphan.pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
        if !orphans.is_empty() {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            // SIGKILL any that didn't exit
            for orphan in &orphans {
                let proc_path = std::path::PathBuf::from(format!("/proc/{}", orphan.pid));
                if proc_path.exists() {
                    tracing::warn!(pid = orphan.pid, "orphan didn't exit, sending SIGKILL");
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(orphan.pid as i32),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                }
            }
        }
    }

    // Reconcile persisted agent state — adopt running agents
    let agent_persistence = AgentPersistence::new();
    if let Err(e) = agent_persistence.load() {
        tracing::error!(
            error = %e,
            "failed to load persisted agent state — running agents will not be adopted \
             and may be left unsupervised"
        );
    }
    if let Ok(agent_state) = agent_persistence.load() {
        let reconciled = agent_persistence.reconcile(agent_state);
        for (name, entry) in &reconciled.agents {
            agent_manager
                .adopt(name, entry, config.agents.get(name))
                .await;
        }
        let _ = agent_persistence.save(&reconciled);

        // Restart adopted agents that need fresh connections to llama-server.
        // After a daemon restart, agents may hold stale CLOSE-WAIT sockets to
        // the old llama-server process and silently fail to send requests.
        //
        // We remove the stale adopted entry first, then start fresh. If the
        // agent uses --replace (like hermes), the new process handles killing
        // the old one via its own PID file. This avoids a race between our
        // stop() SIGTERM and --replace's SIGTERM hitting the same process.
        for name in reconciled.agents.keys() {
            if let Some(agent_config) = config.agents.get(name)
                && agent_config.restart_on_swap
            {
                tracing::info!(agent = %name, "bouncing adopted agent for fresh connection");
                // Remove stale tracking without sending SIGTERM — let --replace handle it
                agent_manager.remove_tracking(name).await;
                match agent_manager.start(name, agent_config).await {
                    Ok(info) => {
                        agent_manager
                            .record_restart(name, "daemon_restart", 0, 0)
                            .await;
                        tracing::info!(agent = %name, pid = info.pid, "agent restarted");
                    }
                    Err(e) => {
                        tracing::warn!(agent = %name, error = %e, "agent restart failed on daemon startup, retrying");
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                        match agent_manager.start(name, agent_config).await {
                            Ok(info) => {
                                agent_manager
                                    .record_restart(name, "daemon_restart", 0, 0)
                                    .await;
                                tracing::info!(agent = %name, pid = info.pid, "agent restarted on retry");
                            }
                            Err(e) => {
                                tracing::error!(agent = %name, error = %e, "agent restart failed after retry")
                            }
                        }
                    }
                }
            }
        }
    }

    // Spawn agent watchdog for restart_on_crash support
    // Note: agent auto-start is deferred until after profile auto-start (below)
    // so agents that depend on the inference port can connect immediately.
    let watchdog_configs: std::collections::HashMap<String, _> = config
        .agents
        .iter()
        .filter(|(_, c)| c.restart_on_crash)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !watchdog_configs.is_empty() {
        tracing::info!(
            agents = ?watchdog_configs.keys().collect::<Vec<_>>(),
            "starting agent watchdog"
        );
        if initial_server_state.is_sleeping() {
            agent_manager.set_dependency_bounce_suppressed(true);
        }
        agent_manager.spawn_watchdog(config.agents.clone());
    }

    // Build hardware profile and HF client
    let hardware_profile = rookery_engine::hardware::build_hardware_profile(gpu_monitor.as_ref());
    tracing::info!(gpu = ?hardware_profile.gpu.as_ref().map(|g| &g.name), cpu = %hardware_profile.cpu.name, "hardware profile built");
    let hf_client = rookery_engine::models::HfClient::new();
    let metrics = Arc::new(metrics::RuntimeMetrics::new());
    let should_auto_start = config.auto_start;
    let auto_start_profile = config.resolve_profile_name(None).to_string();
    let github_token = config.github_token.clone();
    let release_check_interval = config.release_check_interval;

    let state = Arc::new(AppState {
        config_path: rookery_core::config::Config::config_path(),
        config: Arc::new(RwLock::new(config)),
        backend,
        agent_manager,
        metrics,
        gpu_monitor,
        log_buffer,
        state_persistence,
        server_state: RwLock::new(initial_server_state.clone()),
        state_tx,
        cuda_error_tx,
        last_inference_at: AtomicI64::new(if initial_server_state.is_running() {
            chrono::Utc::now().timestamp()
        } else {
            0
        }),
        op_lock: Mutex::new(()),
        hf_client,
        hardware_profile,
        github_client: rookery_engine::releases::GitHubClient::new(github_token.as_deref()),
        release_cache: RwLock::new(rookery_engine::releases::ReleaseCache::default()),
        download_claims: std::sync::Mutex::new(std::collections::HashSet::new()),
    });

    // Auto-start default profile if configured and no server is running.
    //
    // Racing this against the shutdown channel matters: start_profile can sit in
    // backend.start() (holding the backend mutex) or the 120s health wait, and a
    // SIGTERM that arrived meanwhile used to kill the daemon outright — leaving
    // whatever had just been spawned unmanaged. Dropping the future on a signal
    // releases the backend mutex, and the cleanup below stops what was started.
    if should_auto_start
        && !initial_server_state.is_running()
        && !initial_server_state.is_sleeping()
    {
        tracing::info!(profile = %auto_start_profile, "auto-starting default profile");
        // `None` means the shutdown signal won the race. The start future is
        // dropped at the end of this block, before any cleanup runs.
        let outcome = {
            let start = state.start_profile(&auto_start_profile, true);
            tokio::pin!(start);
            // Biased so an already-signalled shutdown wins before the start
            // future is polled even once.
            tokio::select! {
                biased;
                _ = shutdown_requested(&mut shutdown_rx) => None,
                result = &mut start => Some(result),
            }
        };
        match outcome {
            Some(Ok(_)) => {
                tracing::info!(profile = %auto_start_profile, "default profile auto-started")
            }
            Some(Err(e)) => {
                tracing::warn!(profile = %auto_start_profile, error = %e, "failed to auto-start default profile")
            }
            None => {
                tracing::info!(
                    profile = %auto_start_profile,
                    "shutdown requested during auto-start — abandoning start and cleaning up"
                );
                shutdown_cleanup(&state).await;
                tracing::info!("rookeryd shut down");
                return;
            }
        }
    }

    // Auto-start agents configured with auto_start = true
    // This happens AFTER profile auto-start so agents that depend_on_port can connect.
    {
        // Snapshot the list so the config read lock is not held across agent
        // starts or shutdown cleanup.
        let auto_start_agents: Vec<(String, rookery_core::config::AgentConfig)> = {
            let config = state.config.read().await;
            config
                .agents
                .iter()
                .filter(|(_, c)| c.auto_start)
                .map(|(name, cfg)| (name.clone(), cfg.clone()))
                .collect()
        };
        for (name, agent_config) in &auto_start_agents {
            // Check between agents: a stop request during a long sequence must
            // not first start every remaining agent.
            let shutdown_now = *shutdown_rx.borrow();
            if shutdown_now {
                tracing::info!(
                    agent = %name,
                    "shutdown requested during agent auto-start — cleaning up"
                );
                shutdown_cleanup(&state).await;
                tracing::info!("rookeryd shut down");
                return;
            }
            if !state.agent_manager.is_running(name).await {
                tracing::info!(agent = %name, "auto-starting agent");
                match state.agent_manager.start(name, agent_config).await {
                    Ok(info) => tracing::info!(agent = %name, pid = info.pid, "agent auto-started"),
                    Err(e) => {
                        tracing::warn!(agent = %name, error = %e, "failed to auto-start agent")
                    }
                }
            }
        }
    }

    let shutdown_state = state.clone();

    // Spawn inference canary — periodic minimal completion request to detect
    // CUDA zombie state where /health responds but inference is broken.
    // Also triggers immediately on CUDA error patterns in llama-server stderr.
    let canary_state = state.clone();
    let canary_agent_mgr = state.agent_manager.clone();
    tokio::spawn(async move {
        const CANARY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
        let mut cuda_error_rx = canary_state.cuda_error_tx.subscribe();

        loop {
            // Wait for poll interval, CUDA error, or shutdown
            let cuda_error_event;
            tokio::select! {
                _ = tokio::time::sleep(CANARY_INTERVAL) => { cuda_error_event = None; }
                _ = canary_agent_mgr.shutdown_notified() => {
                    tracing::info!("inference canary: shutdown, exiting");
                    return;
                }
                changed = cuda_error_rx.changed() => {
                    if changed.is_err() {
                        tracing::info!("inference canary: CUDA error channel closed, exiting");
                        return;
                    }
                    let error_event = cuda_error_rx.borrow().clone();
                    let Some(error_event_inner) = error_event.clone() else {
                        continue;
                    };
                    // Hold backend lock across check-and-set to close TOCTOU gap
                    // with the swap path which also sets draining under this lock.
                    let backend = canary_state.backend.lock().await;
                    if backend.is_draining() {
                        tracing::debug!(?error_event_inner, "CUDA error during swap/drain, ignoring");
                        cuda_error_event = None;
                    } else {
                        tracing::warn!(?error_event_inner, "CUDA error detected, draining requests and running immediate canary");
                        backend.set_draining(true);
                        cuda_error_event = error_event;
                    }
                    drop(backend);
                }
            }

            if canary_agent_mgr.is_shutting_down() {
                return;
            }

            if let Some(error_event) = cuda_error_event {
                canary::run_canary_check_cuda_error(
                    &canary_state,
                    Some(canary_agent_mgr.shutdown_flag()),
                    Some(error_event),
                )
                .await;
            } else {
                canary::run_canary_check(&canary_state, Some(canary_agent_mgr.shutdown_flag()))
                    .await;
            }
        }
    });

    // Spawn idle auto-sleep watcher.
    let idle_state = state.clone();
    tokio::spawn(async move {
        const IDLE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

        loop {
            tokio::select! {
                _ = tokio::time::sleep(IDLE_POLL_INTERVAL) => {}
                _ = idle_state.agent_manager.shutdown_notified() => {
                    tracing::info!("idle sleep watcher: shutdown, exiting");
                    return;
                }
            }

            if idle_state.agent_manager.is_shutting_down() {
                return;
            }

            let idle_timeout = idle_state.config.read().await.idle_timeout.unwrap_or(0);
            if idle_timeout == 0 {
                continue;
            }

            if !idle_state.current_state().await.is_running() {
                continue;
            }

            let idle_for_secs = chrono::Utc::now().timestamp() - idle_state.last_inference_at();
            if idle_for_secs < idle_timeout as i64 {
                continue;
            }

            let _op_guard = idle_state.op_lock.lock().await;
            if idle_state.agent_manager.is_shutting_down() {
                return;
            }
            if !idle_state.current_state().await.is_running() {
                continue;
            }
            let idle_for_secs = chrono::Utc::now().timestamp() - idle_state.last_inference_at();
            if idle_for_secs < idle_timeout as i64 {
                continue;
            }

            if let Some(profile) = idle_state.current_state().await.profile_name() {
                tracing::info!(
                    profile,
                    idle_timeout_secs = idle_timeout,
                    idle_for_secs,
                    "idle timeout reached, putting server to sleep"
                );
            }

            if let Err(e) = idle_state.sleep_server().await {
                tracing::warn!(error = %e, "failed to put server to sleep");
            }
        }
    });

    // Spawn upstream release monitor — polls GitHub for llama.cpp and vLLM releases.
    let release_state = state.clone();
    tokio::spawn(async move {
        use rookery_engine::releases;

        // Load cached release data from disk
        let cache_path = releases::default_cache_path();
        let cached = releases::ReleaseCache::load(&cache_path);
        *release_state.release_cache.write().await = cached;

        if release_check_interval == 0 {
            tracing::info!("release monitor: disabled (interval=0)");
            return;
        }

        tracing::info!(
            interval_secs = release_check_interval,
            "release monitor: started"
        );

        // Run first check after a short delay (don't block startup)
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;

        loop {
            if release_state.agent_manager.is_shutting_down() {
                return;
            }

            // Which upstream matters is whatever is actually running. A box
            // serving SGLang does not care that llama.cpp shipped a build an
            // hour ago, and rendering inert rows trains you to ignore the panel.
            let (active_backend, active_port) = {
                let current = release_state.current_state().await;
                let config = release_state.config.read().await;
                let port = current
                    .profile_name()
                    .and_then(|p| config.profiles.get(p))
                    .map(|p| p.port)
                    .unwrap_or(8081);
                let backend = match &current {
                    rookery_core::state::ServerState::Running { backend_type, .. } => *backend_type,
                    // Nothing running: fall back to what the default profile
                    // would start, so the panel is still about this machine.
                    _ => config
                        .profiles
                        .get(&config.default_profile)
                        .map(|p| p.backend_type())
                        .unwrap_or_default(),
                };
                (backend, port)
            };
            // Container backends report their own version; only llama.cpp needs
            // the /props-plus-binary-banner dance below. A command backend has
            // no release feed, so neither branch runs for it.
            if let Some(active_repo) = releases::repo_for_backend(active_backend)
                && active_backend != rookery_core::config::BackendType::LlamaServer
            {
                let current_version = match active_backend {
                    rookery_core::config::BackendType::Sglang => {
                        releases::detect_sglang_version(active_port).await.ok()
                    }
                    _ => None,
                };
                let cached_etag = release_state
                    .release_cache
                    .read()
                    .await
                    .get(active_repo)
                    .and_then(|s| s.etag.clone());

                match release_state
                    .github_client
                    .latest_release(active_repo, cached_etag.as_deref())
                    .await
                {
                    Ok(Some((release, new_etag))) => {
                        let mut cache = release_state.release_cache.write().await;
                        let st = cache.get_or_insert(active_repo);
                        let cmp = current_version.as_ref().and_then(|v| {
                            releases::compare_dated_build(
                                v,
                                &release.tag_name,
                                release.published_at,
                            )
                        });
                        if cmp.is_none() {
                            tracing::warn!(
                                repo = active_repo,
                                tag = %release.tag_name,
                                current = current_version.as_ref().map(|v| v.raw.as_str()),
                                "release monitor: cannot compare versions; reporting unknown"
                            );
                        }
                        let (update, ahead) = cmp.unwrap_or((false, false));
                        st.latest = Some(release);
                        st.current_version = current_version.clone();
                        st.update_available = update;
                        st.ahead_of_release = ahead;
                        st.version_comparable = cmp.is_some();
                        st.checked_at = Some(chrono::Utc::now());
                        st.etag = new_etag;
                        tracing::info!(
                            repo = active_repo,
                            update_available = update,
                            ahead,
                            comparable = cmp.is_some(),
                            "release monitor: checked container backend"
                        );
                    }
                    Ok(None) => {
                        let mut cache = release_state.release_cache.write().await;
                        let st = cache.get_or_insert(active_repo);
                        st.checked_at = Some(chrono::Utc::now());
                    }
                    Err(e) => {
                        tracing::warn!(repo = active_repo, error = %e,
                            "release monitor: failed to check container backend");
                    }
                }
            }

            // The llama.cpp path below is skipped for container backends, but we
            // must NOT `continue` past the loop tail: it owns cache persistence
            // and the shutdown-aware sleep, so skipping it would make the
            // monitor ignore shutdown.
            if active_backend == rookery_core::config::BackendType::LlamaServer {
                // Detect current llama-server version
                let current_version = {
                    let current = release_state.current_state().await;
                    let config = release_state.config.read().await;
                    let port = current
                        .profile_name()
                        .and_then(|p| config.profiles.get(p))
                        .map(|p| p.port)
                        .unwrap_or(8081);

                    if current.is_running() {
                        let mut v = releases::detect_llama_version_from_props(port).await.ok();
                        // /props reports "bNNNNN-sha" with no semver, and llama.cpp's
                        // release tags are semver as of v0.2.0 — so on its own the
                        // running server can never be compared against a tag. Borrow
                        // the semver off the binary's --version banner, but only when
                        // both agree on the build number.
                        if let Some(ref mut v) = v
                            && v.semver.is_none()
                            && let Ok(from_binary) =
                                releases::detect_llama_version(&config.llama_server).await
                            && releases::borrow_semver_from_binary(v, &from_binary)
                        {
                            tracing::debug!(
                                build = ?v.build_number,
                                "release monitor: took semver from the llama-server binary banner"
                            );
                        }
                        v
                    } else {
                        releases::detect_llama_version(&config.llama_server)
                            .await
                            .ok()
                    }
                };

                // Clone etag before the GitHub API call to avoid holding read lock
                let cached_etag = release_state
                    .release_cache
                    .read()
                    .await
                    .get("ggml-org/llama.cpp")
                    .and_then(|s| s.etag.clone());

                // Check llama.cpp
                match release_state
                    .github_client
                    .latest_release("ggml-org/llama.cpp", cached_etag.as_deref())
                    .await
                {
                    Ok(Some((release, new_etag))) => {
                        let mut cache = release_state.release_cache.write().await;
                        let repo_state = cache.get_or_insert("ggml-org/llama.cpp");
                        let comparison = current_version
                            .as_ref()
                            .and_then(|v| releases::compare_llama_versions(v, &release.tag_name));
                        if comparison.is_none() {
                            tracing::warn!(
                                tag = %release.tag_name,
                                current = current_version.as_ref().map(|v| v.raw.as_str()),
                                "release monitor: cannot compare llama.cpp versions; \
                                 reporting unknown rather than up-to-date"
                            );
                        }
                        let (update, ahead) = comparison.unwrap_or((false, false));
                        repo_state.latest = Some(release);
                        repo_state.current_version = current_version.clone();
                        repo_state.update_available = update;
                        repo_state.ahead_of_release = ahead;
                        repo_state.version_comparable = comparison.is_some();
                        repo_state.checked_at = Some(chrono::Utc::now());
                        repo_state.etag = new_etag;
                        tracing::info!(
                            tag = repo_state.latest.as_ref().map(|r| r.tag_name.as_str()),
                            update_available = update,
                            ahead = ahead,
                            comparable = comparison.is_some(),
                            "release monitor: checked llama.cpp"
                        );
                    }
                    Ok(None) => {
                        // 304 Not Modified — update timestamp and current version only
                        let mut cache = release_state.release_cache.write().await;
                        let repo_state = cache.get_or_insert("ggml-org/llama.cpp");
                        if let Some(ref cv) = current_version {
                            let comparison = repo_state
                                .latest
                                .as_ref()
                                .and_then(|r| releases::compare_llama_versions(cv, &r.tag_name));
                            let (update, ahead) = comparison.unwrap_or((false, false));
                            repo_state.current_version = Some(cv.clone());
                            repo_state.update_available = update;
                            repo_state.ahead_of_release = ahead;
                            repo_state.version_comparable = comparison.is_some();
                        }
                        repo_state.checked_at = Some(chrono::Utc::now());
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "release monitor: failed to check llama.cpp");
                    }
                }
            } // end llama.cpp-only branch

            // Persist cache
            let cache = release_state.release_cache.read().await;
            if let Err(e) = cache.save(&cache_path) {
                tracing::warn!(error = %e, "release monitor: failed to save cache");
            }

            // Wait for next check or shutdown
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(release_check_interval)) => {}
                _ = release_state.agent_manager.shutdown_notified() => {
                    tracing::info!("release monitor: shutdown, exiting");
                    return;
                }
            }
        }
    });

    let auth_layer = middleware::from_fn_with_state(state.clone(), auth::require_api_key);

    // Lifecycle and config changes run to completion even if the client
    // disconnects; see routes::run_to_completion.
    let detach = middleware::from_fn(routes::run_to_completion);

    let protected_api = Router::new()
        .route("/status", get(routes::get_status))
        .route("/gpu", get(routes::get_gpu))
        .route("/logs", get(routes::get_logs))
        .route("/events", get(sse::get_events))
        .route("/start", post(routes::post_start).layer(detach.clone()))
        .route("/stop", post(routes::post_stop).layer(detach.clone()))
        .route("/sleep", post(routes::post_sleep).layer(detach.clone()))
        .route("/wake", post(routes::post_wake).layer(detach.clone()))
        .route("/swap", post(routes::post_swap).layer(detach.clone()))
        .route("/profiles", get(routes::get_profiles))
        .route("/bench", get(routes::get_bench))
        .route("/agents", get(routes::get_agents))
        .route(
            "/agents/start",
            post(routes::post_agent_start).layer(detach.clone()),
        )
        .route(
            "/agents/stop",
            post(routes::post_agent_stop).layer(detach.clone()),
        )
        .route(
            "/agents/{name}/update",
            post(routes::post_agent_update).layer(detach.clone()),
        )
        .route("/agents/{name}/health", get(routes::get_agent_health))
        .route("/config", get(routes::get_config))
        .route(
            "/config/profile/{name}",
            put(routes::put_profile).layer(detach.clone()),
        )
        .route("/reload", post(routes::post_reload).layer(detach))
        .route("/model-info", get(routes::get_model_info))
        .route("/server-stats", get(routes::get_server_stats))
        .route("/chat", post(routes::post_chat))
        .route("/hardware", get(routes::get_hardware))
        .route("/models/search", get(routes::get_models_search))
        .route("/models/quants", get(routes::get_models_quants))
        .route("/models/recommend", get(routes::get_models_recommend))
        .route("/models/cached", get(routes::get_models_cached))
        .route("/models/pull", post(routes::post_models_pull))
        .route("/releases", get(routes::get_releases))
        .route_layer(auth_layer);

    let app = Router::new()
        .route("/api/health", get(routes::get_health))
        .nest("/api", protected_api)
        .route("/metrics", get(routes::get_metrics))
        .fallback(routes::get_dashboard)
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)) // 1MB request body limit
        .with_state(state);

    tracing::info!(%listen, "rookeryd starting");
    tracing::info!(%listen, "dashboard at http://{listen}/");

    tracing::info!(%listen, "rookeryd listening");

    // Run axum in a spawned task so we can abort it on shutdown
    let server_handle = tokio::spawn(axum::serve(listener, app).into_future());

    // Wait for the signal handler registered at the top of main. Installing it
    // there means a SIGTERM that arrives during startup is already buffered here
    // instead of killing the daemon with the default disposition.
    shutdown_requested(&mut shutdown_rx).await;

    // Set shutdown flag before aborting so in-flight handlers stop spawning
    // backends; then abort the server (don't wait for SSE streams to drain).
    shutdown_state.agent_manager.begin_shutdown();
    server_handle.abort();

    shutdown_cleanup(&shutdown_state).await;
    tracing::info!("rookeryd shut down");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install CTRL+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => tracing::info!("received CTRL+C"),
        () = terminate => tracing::info!("received SIGTERM"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use rookery_core::config::BackendType;
    use rookery_core::error::{Error, Result};

    struct MockBackend {
        running: bool,
    }

    #[async_trait]
    impl InferenceBackend for MockBackend {
        fn backend_type(&self) -> BackendType {
            BackendType::LlamaServer
        }

        async fn start(&self, _config: &Config, _profile: &str) -> Result<BackendInfo> {
            Err(Error::ConfigValidation("not used in test".into()))
        }

        async fn stop(&self) -> Result<()> {
            Ok(())
        }

        async fn is_running(&self) -> bool {
            self.running
        }

        async fn process_info(&self) -> Option<BackendInfo> {
            None
        }

        async fn adopt(&self, _info: BackendInfo) -> Result<()> {
            Ok(())
        }

        async fn to_server_state(&self) -> ServerState {
            ServerState::Stopped
        }

        fn is_draining(&self) -> bool {
            false
        }

        fn set_draining(&self, _draining: bool) {}
    }

    #[tokio::test]
    async fn test_reconciled_backend_alive_uses_pid_check_for_llama_server() {
        let backend = MockBackend { running: false };
        let alive =
            reconciled_backend_alive(BackendType::LlamaServer, std::process::id(), &backend).await;
        assert!(alive, "llama-server reconciliation should use PID liveness");
    }

    #[tokio::test]
    async fn test_reconciled_backend_alive_does_not_pre_gate_vllm_on_fresh_backend() {
        // A backend constructed during reconciliation has no container identity
        // yet, so is_running() is false. Liveness must be left to adopt() and
        // the health/inference gates, so this must still return true.
        let backend = MockBackend { running: false };
        let alive = reconciled_backend_alive(BackendType::Vllm, 0, &backend).await;
        assert!(
            alive,
            "vLLM reconciliation must not pre-gate on is_running() of a fresh backend"
        );
    }

    #[tokio::test]
    async fn test_reconciled_backend_alive_does_not_pre_gate_sglang_on_fresh_backend() {
        let backend = MockBackend { running: false };
        let alive = reconciled_backend_alive(BackendType::Sglang, 0, &backend).await;
        assert!(
            alive,
            "SGLang reconciliation must not pre-gate on is_running() of a fresh backend"
        );
    }

    #[tokio::test]
    async fn test_shutdown_op_lock_acquired_when_free() {
        let op_lock = Mutex::new(());
        assert!(
            acquire_shutdown_op_lock(&op_lock).await.is_some(),
            "shutdown must take op_lock so it can't stop a backend mid-swap"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_shutdown_op_lock_wait_is_bounded() {
        // A swap holds op_lock for up to ~135s; systemd SIGKILLs us at 90s
        // (rookery.service.in), and cleanup itself has a budget below that.
        assert!(
            SHUTDOWN_OP_LOCK_WAIT < SHUTDOWN_CLEANUP_BUDGET,
            "the op_lock wait must leave room for the rest of teardown"
        );
        assert!(
            SHUTDOWN_CLEANUP_BUDGET < std::time::Duration::from_secs(90),
            "total cleanup must stay inside rookery.service.in TimeoutStopSec=90"
        );

        let op_lock = Mutex::new(());
        let held = op_lock.lock().await;

        let start = tokio::time::Instant::now();
        assert!(
            acquire_shutdown_op_lock(&op_lock).await.is_none(),
            "shutdown must give up on a stuck op_lock, not block until SIGKILL"
        );
        assert!(start.elapsed() >= SHUTDOWN_OP_LOCK_WAIT);

        drop(held);
    }

    /// A start/swap/canary holding the backend mutex must not make final cleanup
    /// wait forever; `stop_backend_bounded` gives up on the lock.
    #[tokio::test(start_paused = true)]
    async fn test_stop_backend_bounded_gives_up_on_held_mutex() {
        let backend: Mutex<Box<dyn InferenceBackend>> =
            Mutex::new(Box::new(MockBackend { running: false }));
        let held = backend.lock().await;

        // start_paused auto-advances once the only pending work is the timeout.
        tokio::time::timeout(
            SHUTDOWN_BACKEND_LOCK_WAIT + std::time::Duration::from_secs(5),
            stop_backend_bounded(&backend),
        )
        .await
        .expect("cleanup must not block on the backend mutex");

        drop(held);
    }

    /// A skipped backend stop must not persist `Stopped`: the next boot would then
    /// ignore a server that may still be running.
    #[tokio::test(start_paused = true)]
    async fn test_shutdown_cleanup_keeps_state_when_backend_stop_skipped() {
        let info = BackendInfo {
            pid: Some(99999),
            container_id: None,
            port: 19876,
            profile: "test".into(),
            started_at: chrono::Utc::now(),
            backend_type: BackendType::LlamaServer,
            command_line: vec!["mock-server".into()],
            exe_path: None,
            start_ticks: None,
        };
        let (_dir, state) = crate::test_utils::build_test_app_state(Some(Box::new(
            crate::test_utils::MockBackend::running_with(info),
        )));
        crate::test_utils::sync_state_from_backend(&state).await;

        let held = state.backend.lock().await;
        shutdown_cleanup(&state).await;
        assert!(
            state.state_persistence.load().unwrap().is_running(),
            "Stopped persisted although the backend stop was skipped"
        );
        drop(held);

        // With the mutex free the stop runs, and only then is Stopped persisted.
        shutdown_cleanup(&state).await;
        assert!(matches!(
            state.state_persistence.load().unwrap(),
            ServerState::Stopped
        ));
    }

    #[tokio::test]
    async fn test_shutdown_requested_already_signalled_returns_immediately() {
        let (_tx, mut rx) = watch::channel(true);
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            shutdown_requested(&mut rx),
        )
        .await
        .expect("an already-sent signal must be observed without waiting");
    }
}
