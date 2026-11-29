use chrono::Utc;
use rookery_core::config::{BackendType, Config};
use rookery_core::error::{Error, Result};
use rookery_core::state::ServerState;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, watch};

use crate::backend::BackendErrorEvent;
use crate::logs::LogBuffer;

/// Check if a PID is alive and not a zombie.
/// Reads /proc/{pid}/stat and checks the state field (3rd field).
/// Returns false for zombies (state 'Z') and non-existent processes.
pub fn is_pid_alive(pid: u32) -> bool {
    let stat_path = format!("/proc/{pid}/stat");
    match std::fs::read_to_string(&stat_path) {
        Ok(content) => {
            // Format: "pid (comm) state ..."
            // The comm field can contain spaces and parens, so find the last ')' first
            if let Some(pos) = content.rfind(')') {
                let after_comm = &content[pos + 1..];
                let state = after_comm.trim().chars().next().unwrap_or('?');
                state != 'Z'
            } else {
                false
            }
        }
        Err(_) => false,
    }
}

/// Read the process start time from `/proc/{pid}/stat` field 22.
///
/// The value is in clock ticks since boot. Combined with the PID it identifies
/// a process across PID reuse: a recycled PID has a different start time.
/// Returns `None` if the process is gone or the file cannot be parsed.
pub fn pid_start_ticks(pid: u32) -> Option<u64> {
    let content = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The comm field (2) may contain spaces and parens, so split after the
    // last ')'. The next token is field 3 (state); start time is field 22,
    // i.e. index 19 in that suffix.
    let pos = content.rfind(')')?;
    content[pos + 1..]
        .split_whitespace()
        .nth(19)
        .and_then(|token| token.parse().ok())
}

/// True when `pid` still belongs to the process recorded with `expected_ticks`.
/// When no ticks were recorded we cannot tell, so treat it as a match.
fn matches_recorded_ticks(pid: u32, expected_ticks: Option<u64>) -> bool {
    match expected_ticks {
        Some(ticks) => pid_start_ticks(pid) == Some(ticks),
        None => true,
    }
}

pub struct ProcessManager {
    child: Arc<Mutex<Option<Child>>>,
    info: Arc<Mutex<Option<ProcessInfo>>>,
    log_buffer: Arc<LogBuffer>,
    draining: AtomicBool,
    daemon_error_tx: Option<watch::Sender<Option<BackendErrorEvent>>>,
    /// Reported in server state and CUDA error events.
    backend_type: BackendType,
}

#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub pid: u32,
    pub port: u16,
    pub profile: String,
    pub started_at: chrono::DateTime<Utc>,
    pub command_line: Vec<String>,
    pub exe_path: PathBuf,
    /// `/proc/<pid>/stat` start time captured at spawn.
    pub start_ticks: Option<u64>,
}

impl ProcessManager {
    pub fn new(log_buffer: Arc<LogBuffer>) -> Self {
        Self::new_with_error_notifier(log_buffer, None)
    }

    pub fn new_with_error_notifier(
        log_buffer: Arc<LogBuffer>,
        daemon_error_tx: Option<watch::Sender<Option<BackendErrorEvent>>>,
    ) -> Self {
        Self {
            child: Arc::new(Mutex::new(None)),
            info: Arc::new(Mutex::new(None)),
            log_buffer,
            draining: AtomicBool::new(false),
            daemon_error_tx,
            backend_type: BackendType::LlamaServer,
        }
    }

    /// Supervise a process for a backend other than llama-server.
    pub fn with_backend_type(mut self, backend_type: BackendType) -> Self {
        self.backend_type = backend_type;
        self
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub fn set_draining(&self, draining: bool) {
        self.draining.store(draining, Ordering::SeqCst);
    }

    pub async fn start(&self, config: &Config, profile_name: &str) -> Result<ProcessInfo> {
        // Check if already running
        if self.is_running().await {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "server is already running",
            )));
        }

        let args = config.resolve_command_line(profile_name)?;
        let profile = config
            .profiles
            .get(profile_name)
            .ok_or_else(|| Error::ProfileNotFound(profile_name.into()))?;

        tracing::info!(profile = profile_name, backend = %self.backend_type, "starting server");
        tracing::debug!(args = ?args, "command line");

        // args[0] is the program to exec: llama-server, or the first element
        // of the profile's command_prefix.
        let (binary, cmd_args) = args.split_first().ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "empty command line",
            ))
        })?;

        let mut cmd = Command::new(binary);
        cmd.args(cmd_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false); // we manage lifecycle explicitly
        if let Some(c) = &profile.command {
            cmd.envs(&c.env);
            if let Some(dir) = &c.workdir {
                cmd.current_dir(dir);
            }
        }
        let mut child = cmd.spawn().map_err(Error::Io)?;

        let pid = child
            .id()
            .ok_or_else(|| Error::Io(std::io::Error::other("failed to get child PID")))?;

        // Protect llama-server from OOM killer (requires CAP_SYS_RESOURCE or root)
        let oom_path = format!("/proc/{pid}/oom_score_adj");
        if let Err(e) = std::fs::write(&oom_path, "-900") {
            tracing::warn!(pid, error = %e, "failed to set oom_score_adj");
        } else {
            tracing::info!(pid, "set oom_score_adj to -900");
        }

        let info = ProcessInfo {
            pid,
            port: profile.port,
            profile: profile_name.to_string(),
            started_at: Utc::now(),
            command_line: args.clone(),
            // With a command_prefix the spawned process is the wrapper (or its
            // interpreter), not llama-server. spawn() returns after exec, so the
            // link already names the real executable that adoption will see.
            exe_path: std::fs::read_link(format!("/proc/{pid}/exe"))
                .unwrap_or_else(|_| PathBuf::from(binary)),
            start_ticks: pid_start_ticks(pid),
        };

        // Capture stdout/stderr into log buffer
        let log_buf = self.log_buffer.clone();
        if let Some(stderr) = child.stderr.take() {
            let buf = log_buf.clone();
            let daemon_error_tx = self.daemon_error_tx.clone();
            let backend_type = self.backend_type;
            tokio::spawn(async move {
                let reader = BufReader::new(stderr);
                let mut lines = reader.lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    // Detect CUDA errors to trigger immediate canary
                    let lower = line.to_ascii_lowercase();
                    if lower.contains("cuda error") || lower.contains("ggml_cuda_error") {
                        tracing::error!("CUDA error detected in stderr: {line}");
                        if let Some(tx) = &daemon_error_tx {
                            let _ = tx.send(Some(BackendErrorEvent {
                                backend_type,
                                pid: Some(pid),
                                container_id: None,
                            }));
                        }
                    }
                    buf.push(line);
                }
            });
        }
        if let Some(stdout) = child.stdout.take() {
            let buf = log_buf;
            tokio::spawn(async move {
                let reader = BufReader::new(stdout);
                let mut lines = reader.lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    buf.push(line);
                }
            });
        }

        *self.child.lock().await = Some(child);
        *self.info.lock().await = Some(info.clone());

        Ok(info)
    }

    pub async fn stop(&self) -> Result<()> {
        let mut child_lock = self.child.lock().await;

        if let Some(ref mut child) = *child_lock {
            let pid = child.id();
            tracing::info!(?pid, "stopping llama-server (owned child)");

            // Try SIGTERM first
            if let Some(pid) = pid {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGTERM,
                );
            }

            // Wait up to 10 seconds for graceful exit
            let wait_result =
                tokio::time::timeout(std::time::Duration::from_secs(10), child.wait()).await;

            match wait_result {
                Ok(Ok(status)) => {
                    tracing::info!(?status, "llama-server exited gracefully");
                }
                _ => {
                    tracing::warn!("llama-server did not exit in time, sending SIGKILL");
                    let _ = child.kill().await;
                }
            }
        } else if let Some((pid, start_ticks)) = {
            let info = self.info.lock().await;
            info.as_ref().map(|info| (info.pid, info.start_ticks))
        } {
            // No child handle (daemon restarted), but we know the PID — kill by PID
            tracing::info!(pid, "stopping llama-server (orphan PID, no child handle)");

            if !matches_recorded_ticks(pid, start_ticks) {
                tracing::warn!(
                    pid,
                    "orphan PID was recycled by another process, refusing to signal"
                );
                *child_lock = None;
                *self.info.lock().await = None;
                return Ok(());
            }

            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );

            // Wait for process to exit
            for _ in 0..20 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let proc_path = std::path::PathBuf::from(format!("/proc/{pid}"));
                if !proc_path.exists() {
                    tracing::info!(pid, "orphan llama-server exited");
                    break;
                }
                // The PID may have exited and been reused while we waited.
                // Never signal a process that no longer matches the record.
                if !matches_recorded_ticks(pid, start_ticks) {
                    tracing::warn!(
                        pid,
                        "orphan PID was recycled during shutdown wait, refusing to signal"
                    );
                    *child_lock = None;
                    *self.info.lock().await = None;
                    return Ok(());
                }
            }

            // SIGKILL if still alive
            let proc_path = std::path::PathBuf::from(format!("/proc/{pid}"));
            if proc_path.exists() {
                if !matches_recorded_ticks(pid, start_ticks) {
                    tracing::warn!(
                        pid,
                        "orphan PID was recycled before SIGKILL, refusing to signal"
                    );
                    *child_lock = None;
                    *self.info.lock().await = None;
                    return Ok(());
                }
                tracing::warn!(pid, "orphan didn't exit, sending SIGKILL");
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }

        *child_lock = None;
        *self.info.lock().await = None;

        Ok(())
    }

    /// Adopt an existing process by PID (used when daemon restarts and finds a running server).
    pub async fn adopt(&self, info: ProcessInfo) {
        let mut info = info;
        if info.start_ticks.is_none() {
            // The caller had no recorded identity (older state file, or a
            // backend that does not persist ticks) — capture the live one.
            info.start_ticks = pid_start_ticks(info.pid);
        }
        tracing::info!(pid = info.pid, profile = %info.profile, "adopting existing llama-server");
        // Drop any stale child handle first — otherwise is_running()/stop() would
        // act on the old child while `info` describes the adopted process.
        *self.child.lock().await = None;
        *self.info.lock().await = Some(info);
        // No child handle — stop() will fall back to kill-by-PID
    }

    pub async fn is_running(&self) -> bool {
        let mut child_lock = self.child.lock().await;
        if let Some(ref mut child) = *child_lock {
            matches!(child.try_wait(), Ok(None))
        } else {
            // No child handle — check by PID (adopted process), excluding zombies
            if let Some(info) = self.info.lock().await.as_ref() {
                is_pid_alive(info.pid) && matches_recorded_ticks(info.pid, info.start_ticks)
            } else {
                false
            }
        }
    }

    pub async fn process_info(&self) -> Option<ProcessInfo> {
        self.info.lock().await.clone()
    }

    /// Re-read `/proc/<pid>/exe` into `exe_path`.
    ///
    /// A wrapper script that ends in `exec <server>` is still the shell when
    /// spawn() returns, so the link read there names the interpreter. Once the
    /// server answers health the exec has happened, and adoption after a daemon
    /// restart must look for the server, not the shell that is long gone.
    pub async fn refresh_exe_path(&self) {
        if let Some(info) = self.info.lock().await.as_mut()
            && let Ok(exe) = std::fs::read_link(format!("/proc/{}/exe", info.pid))
        {
            info.exe_path = exe;
        }
    }

    pub async fn to_server_state(&self) -> ServerState {
        let alive = self.is_running().await;
        let info = self.info.lock().await.clone();

        match (alive, info) {
            (true, Some(mut info)) => {
                // Re-read identity at persistence time. With a command_prefix
                // wrapper the exec may have happened after spawn (and after
                // readiness checks), so the spawn-time exe can be the wrapper.
                // Adoption compares this link, so persist the live one; fall
                // back to the spawn-time values if /proc is unreadable.
                if let Ok(exe) = std::fs::read_link(format!("/proc/{}/exe", info.pid)) {
                    info.exe_path = exe;
                }
                if let Some(ticks) = pid_start_ticks(info.pid) {
                    info.start_ticks = Some(ticks);
                }
                ServerState::Running {
                    profile: info.profile,
                    pid: info.pid,
                    port: info.port,
                    since: info.started_at,
                    command_line: info.command_line,
                    exe_path: Some(info.exe_path),
                    start_ticks: info.start_ticks,
                    backend_type: self.backend_type,
                    container_id: None,
                }
            }
            _ => ServerState::Stopped,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rookery_core::config::{Config, Model, Profile};
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    // ── Test helpers ──────────────────────────────────────────────────

    /// Build a minimal Config with a given binary path and port.
    /// The binary is called via `Command::new(binary).args(cmd_args)` where
    /// `cmd_args` contains all llama-server flags. Use a wrapper script
    /// (see `make_sleep_script`) that ignores these flags.
    fn make_test_config(binary: &str, port: u16) -> Config {
        Config {
            llama_server: PathBuf::from(binary),
            default_profile: "test".into(),
            listen: "127.0.0.1:19876".parse().unwrap(),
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
                    sglang: None,
                    command: None,
                    model: "test_model".into(),
                    port,
                    llama_server: None,
                    vllm: None,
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

    /// Write an executable script to a path, ensuring the file handle is fully
    /// closed and synced before returning. This prevents ETXTBSY errors when
    /// the script is immediately executed.
    fn write_test_script(path: &std::path::Path, content: &str) {
        use std::io::Write;
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f.sync_all().unwrap();
        drop(f);
        std::fs::set_permissions(path, PermissionsExt::from_mode(0o755)).unwrap();
        // Brief pause to ensure filesystem has fully released the file handle.
        // Prevents ETXTBSY on Linux when multiple test threads write scripts.
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    /// Create a temp script that ignores all arguments and just sleeps.
    /// Returns (TempDir, script_path_string). TempDir must be kept alive
    /// for the duration of the test to prevent cleanup.
    fn make_sleep_script() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("fake_server.sh");
        write_test_script(&script_path, "#!/bin/sh\nsleep 300\n");
        let path_str = script_path.to_str().unwrap().to_string();
        (dir, path_str)
    }

    // ── Existing is_pid_alive tests ───────────────────────────────────

    #[test]
    fn test_is_pid_alive_current_process() {
        let pid = std::process::id();
        assert!(is_pid_alive(pid), "current process should be alive");
    }

    #[test]
    fn test_is_pid_alive_nonexistent() {
        assert!(!is_pid_alive(999_999_999));
    }

    #[test]
    fn test_is_pid_alive_pid_1() {
        assert!(is_pid_alive(1));
    }

    #[test]
    fn test_is_pid_alive_parses_stat() {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", std::process::id()));
        assert!(stat.is_ok());
        let content = stat.unwrap();
        let pos = content.rfind(')').unwrap();
        let state = content[pos + 1..].trim().chars().next().unwrap();
        // Process may be R (running), S (sleeping), or D (disk sleep) — all are alive, not Z (zombie)
        assert!(
            matches!(state, 'R' | 'S' | 'D'),
            "test process should be alive (R/S/D), got '{state}'"
        );
    }

    // ── Start-ticks identity tests ────────────────────────────────────

    #[test]
    fn test_pid_start_ticks_current_process_is_some_and_stable() {
        let pid = std::process::id();
        let first = pid_start_ticks(pid).expect("current process should have start ticks");
        let second = pid_start_ticks(pid).expect("current process should have start ticks");
        assert_eq!(
            first, second,
            "start ticks must not change for a live process"
        );
        assert!(first > 0, "start ticks should be positive, got {first}");
        assert_eq!(
            pid_start_ticks(999_999_999),
            None,
            "missing process should have no start ticks"
        );
    }

    // ── ProcessManager lifecycle tests ────────────────────────────────

    /// 1. start() spawns child and reports correct ProcessInfo fields (pid, port, profile, started_at)
    #[tokio::test]
    async fn test_start_returns_correct_process_info() {
        let (_dir, script) = make_sleep_script();
        let config = make_test_config(&script, 19001);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        let info = pm
            .start(&config, "test")
            .await
            .expect("start should succeed");

        assert!(info.pid > 0, "PID should be positive");
        assert_eq!(info.port, 19001, "port should match profile config");
        assert_eq!(info.profile, "test", "profile name should match");
        // The script is interpreted, so the recorded exe is the shell that runs
        // it, the same way a wrapper in command_prefix would be recorded.
        assert_ne!(info.exe_path, PathBuf::from(&script));
        assert!(info.exe_path.is_absolute() && info.exe_path.exists());
        assert!(
            !info.command_line.is_empty(),
            "command_line should be populated"
        );
        assert_eq!(
            info.command_line[0], script,
            "first arg should be the binary"
        );
        // started_at should be recent (within last 5 seconds)
        let elapsed = Utc::now() - info.started_at;
        assert!(
            elapsed.num_seconds() < 5,
            "started_at should be recent, was {elapsed}"
        );
        // Process should actually be running
        assert!(
            pm.is_running().await,
            "process should be running after start"
        );

        // Clean up
        pm.stop().await.unwrap();
    }

    /// 2. start() captures stdout into LogBuffer
    #[tokio::test]
    async fn test_start_captures_stdout_into_log_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("test_echo.sh");
        write_test_script(
            &script_path,
            "#!/bin/sh\necho 'hello from test stdout'\necho 'second line'\nsleep 300\n",
        );

        let config = make_test_config(script_path.to_str().unwrap(), 19002);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer.clone());

        let info = pm
            .start(&config, "test")
            .await
            .expect("start should succeed");
        assert!(info.pid > 0);

        // Wait a moment for stdout to be captured by the async reader
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let lines = log_buffer.last_n(10);
        assert!(
            lines.iter().any(|l| l.contains("hello from test stdout")),
            "LogBuffer should contain stdout output, got: {lines:?}"
        );

        // Clean up
        pm.stop().await.unwrap();
    }

    /// 3. stop() on owned child — verify process dies, is_running returns false
    #[tokio::test]
    async fn test_stop_owned_child_kills_process() {
        let (_dir, script) = make_sleep_script();
        let config = make_test_config(&script, 19003);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        let info = pm.start(&config, "test").await.unwrap();
        assert!(pm.is_running().await, "should be running after start");
        let pid = info.pid;

        pm.stop().await.expect("stop should succeed");

        assert!(!pm.is_running().await, "should not be running after stop");
        assert!(
            pm.process_info().await.is_none(),
            "process_info should be None after stop"
        );
        // The OS process should also be dead
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !is_pid_alive(pid),
            "OS process with PID {pid} should be dead after stop"
        );
    }

    /// 4. stop() when idle — returns Ok (no-op)
    #[tokio::test]
    async fn test_stop_when_idle_is_noop() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        // stop() on a freshly-created ProcessManager should be fine
        let result = pm.stop().await;
        assert!(result.is_ok(), "stop on idle should return Ok");
        assert!(!pm.is_running().await, "should not be running");
    }

    /// 5. adopt() then is_running() — returns true for live PID
    #[tokio::test]
    async fn test_adopt_then_is_running_for_live_pid() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        // Spawn a long-running process that we can adopt
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();

        let info = ProcessInfo {
            start_ticks: None,
            pid,
            port: 19005,
            profile: "adopted".into(),
            started_at: Utc::now(),
            command_line: vec!["/bin/sleep".into(), "60".into()],
            exe_path: PathBuf::from("/bin/sleep"),
        };

        pm.adopt(info).await;

        assert!(
            pm.is_running().await,
            "adopted process with live PID should be running"
        );

        let proc_info = pm.process_info().await;
        assert!(proc_info.is_some());
        assert_eq!(proc_info.unwrap().pid, pid);

        // Clean up: stop the adopted process
        pm.stop().await.unwrap();
        // Also clean up the original child handle
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    /// 6. adopt() then stop() — kills by PID (no child handle)
    #[tokio::test]
    async fn test_adopt_then_stop_kills_by_pid() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        // Spawn a real process to adopt
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();

        let info = ProcessInfo {
            start_ticks: None,
            pid,
            port: 19006,
            profile: "adopted".into(),
            started_at: Utc::now(),
            command_line: vec!["/bin/sleep".into(), "60".into()],
            exe_path: PathBuf::from("/bin/sleep"),
        };

        pm.adopt(info).await;
        assert!(pm.is_running().await, "should be running after adopt");

        // stop() should use the kill-by-PID path since there's no child handle
        pm.stop()
            .await
            .expect("stop should succeed for adopted process");

        assert!(!pm.is_running().await, "should not be running after stop");

        // Give the OS a moment to clean up
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !is_pid_alive(pid),
            "PID {pid} should be dead after stop on adopted process"
        );

        // Clean up child handle (already dead, but wait to reap)
        let _ = child.wait().await;
    }

    /// 7. is_running() returns false after process exits on its own
    #[tokio::test]
    async fn test_is_running_false_after_process_exits() {
        // Use a script that exits quickly
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("test_exit.sh");
        write_test_script(&script_path, "#!/bin/sh\nexit 0\n");

        let config = make_test_config(script_path.to_str().unwrap(), 19007);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        pm.start(&config, "test").await.unwrap();

        // Wait for the process to exit
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        assert!(
            !pm.is_running().await,
            "is_running should return false after process exits on its own"
        );
    }

    /// 8. to_server_state() returns correct Running state with PID/port
    #[tokio::test]
    async fn test_to_server_state_returns_running_when_active() {
        let (_dir, script) = make_sleep_script();
        let config = make_test_config(&script, 19008);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        let info = pm.start(&config, "test").await.unwrap();

        let state = pm.to_server_state().await;
        match state {
            ServerState::Running {
                profile, pid, port, ..
            } => {
                assert_eq!(profile, "test");
                assert_eq!(pid, info.pid);
                assert_eq!(port, 19008);
            }
            other => panic!("expected Running state, got {other:?}"),
        }

        pm.stop().await.unwrap();
    }

    /// 9. to_server_state() returns Stopped when nothing running
    #[tokio::test]
    async fn test_to_server_state_returns_stopped_when_idle() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        let state = pm.to_server_state().await;
        assert!(
            matches!(state, ServerState::Stopped),
            "expected Stopped, got {state:?}"
        );
    }

    /// to_server_state() re-reads the live exe link and start ticks at
    /// persistence time, so an exec'ing wrapper is stored as llama-server.
    #[tokio::test]
    async fn test_to_server_state_refreshes_identity_from_proc() {
        let (_dir, script) = make_sleep_script();
        let config = make_test_config(&script, 19018);
        let pm = ProcessManager::new(Arc::new(LogBuffer::new(100)));

        let info = pm.start(&config, "test").await.unwrap();
        let live_exe = std::fs::read_link(format!("/proc/{}/exe", info.pid)).unwrap();
        let live_ticks = pid_start_ticks(info.pid).expect("live ticks");

        // Simulate a wrapper that exec'd after spawn: the in-memory identity is
        // stale and no longer names the process that is actually running.
        {
            let mut guard = pm.info.lock().await;
            let stored = guard.as_mut().unwrap();
            stored.exe_path = PathBuf::from("/nonexistent/wrapper");
            stored.start_ticks = Some(0);
        }

        match pm.to_server_state().await {
            ServerState::Running {
                exe_path,
                start_ticks,
                ..
            } => {
                assert_eq!(
                    exe_path,
                    Some(live_exe),
                    "exe_path should be the live /proc link"
                );
                assert_eq!(
                    start_ticks,
                    Some(live_ticks),
                    "start_ticks should be re-read from /proc"
                );
            }
            other => panic!("expected Running state, got {other:?}"),
        }

        pm.stop().await.unwrap();
    }

    /// An adopted process whose recorded start ticks no longer match the PID
    /// must not report running and must never be signalled.
    #[tokio::test]
    async fn test_adopted_recycled_pid_is_not_running_and_not_signalled() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let recorded = pid_start_ticks(pid).expect("live ticks");

        let info = ProcessInfo {
            pid,
            port: 19019,
            profile: "adopted".into(),
            started_at: Utc::now(),
            command_line: vec!["/bin/sleep".into(), "60".into()],
            exe_path: PathBuf::from("/bin/sleep"),
            start_ticks: Some(recorded + 1),
        };
        pm.adopt(info).await;

        assert!(
            !pm.is_running().await,
            "a PID with different start ticks must not report running"
        );
        assert!(
            matches!(pm.to_server_state().await, ServerState::Stopped),
            "recycled PID must persist as Stopped"
        );

        pm.stop().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            is_pid_alive(pid),
            "stop() must not signal a PID that was recycled"
        );

        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    /// 12. CUDA error detection in stderr triggers the daemon error notifier
    #[tokio::test]
    async fn test_cuda_error_detection_in_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("test_cuda_error.sh");
        write_test_script(
            &script_path,
            "#!/bin/sh\necho 'CUDA error: out of memory' >&2\nsleep 300\n",
        );

        let config = make_test_config(script_path.to_str().unwrap(), 19012);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let (cuda_tx, mut cuda_rx) = watch::channel(None);
        let pm = ProcessManager::new_with_error_notifier(log_buffer, Some(cuda_tx));

        pm.start(&config, "test")
            .await
            .expect("start should succeed");

        // Wait for the CUDA error to be detected in stderr
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(3), cuda_rx.changed()).await;

        assert!(
            result.is_ok(),
            "CUDA error should notify the daemon within timeout"
        );
        assert!(
            cuda_rx.borrow().is_some(),
            "daemon error notifier should carry a BackendErrorEvent"
        );

        pm.stop().await.unwrap();
    }

    /// 13. is_draining() returns false by default
    #[test]
    fn test_is_draining_default_false() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        assert!(!pm.is_draining(), "is_draining should be false by default");
    }

    /// 14. set_draining() toggles the flag correctly
    #[test]
    fn test_set_draining_toggles_flag() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        assert!(!pm.is_draining());

        pm.set_draining(true);
        assert!(
            pm.is_draining(),
            "should be draining after set_draining(true)"
        );

        pm.set_draining(false);
        assert!(
            !pm.is_draining(),
            "should not be draining after set_draining(false)"
        );

        // Toggle again to verify it's not a one-time thing
        pm.set_draining(true);
        assert!(pm.is_draining());
    }

    /// start() when already running returns an error
    #[tokio::test]
    async fn test_start_when_already_running_returns_error() {
        let (_dir, script) = make_sleep_script();
        let config = make_test_config(&script, 19015);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        pm.start(&config, "test")
            .await
            .expect("first start should succeed");
        assert!(pm.is_running().await);

        let result = pm.start(&config, "test").await;
        assert!(
            result.is_err(),
            "start on already-running should return error"
        );
        let err = result.unwrap_err();
        let err_msg = format!("{err}");
        assert!(
            err_msg.contains("already running"),
            "error should mention 'already running', got: {err_msg}"
        );

        pm.stop().await.unwrap();
    }

    /// CUDA error notifier does not fire for normal (non-CUDA) stderr output
    #[tokio::test]
    async fn test_cuda_error_not_triggered_by_normal_output() {
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("test_normal_output.sh");
        write_test_script(
            &script_path,
            "#!/bin/sh\necho 'normal log output' >&2\necho 'all systems go' >&2\nsleep 300\n",
        );

        let config = make_test_config(script_path.to_str().unwrap(), 19016);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let (cuda_tx, mut cuda_rx) = watch::channel(None);
        let pm = ProcessManager::new_with_error_notifier(log_buffer, Some(cuda_tx));

        pm.start(&config, "test")
            .await
            .expect("start should succeed");

        // Wait briefly for stderr to be processed
        let result =
            tokio::time::timeout(std::time::Duration::from_millis(500), cuda_rx.changed()).await;

        assert!(
            result.is_err(),
            "CUDA error notifier should NOT fire for normal stderr output"
        );

        pm.stop().await.unwrap();
    }

    /// process_info() returns None when no process is running
    #[tokio::test]
    async fn test_process_info_none_when_idle() {
        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer);

        assert!(
            pm.process_info().await.is_none(),
            "process_info should be None when idle"
        );
    }

    /// ggml_cuda_error variant also triggers the daemon error notifier
    #[tokio::test]
    async fn test_ggml_cuda_error_detection_in_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("test_ggml_cuda.sh");
        write_test_script(
            &script_path,
            "#!/bin/sh\necho 'ggml_cuda_error: device kernel launch failed' >&2\nsleep 300\n",
        );

        let config = make_test_config(script_path.to_str().unwrap(), 19017);
        let log_buffer = Arc::new(LogBuffer::new(100));
        let (cuda_tx, mut cuda_rx) = watch::channel(None);
        let pm = ProcessManager::new_with_error_notifier(log_buffer, Some(cuda_tx));

        pm.start(&config, "test")
            .await
            .expect("start should succeed");

        let result =
            tokio::time::timeout(std::time::Duration::from_secs(3), cuda_rx.changed()).await;

        assert!(
            result.is_ok(),
            "ggml_cuda_error should notify the daemon error channel"
        );
        assert!(cuda_rx.borrow().is_some());

        pm.stop().await.unwrap();
    }

    /// A `[command]` profile: argv runs verbatim, with its env and workdir applied.
    #[tokio::test]
    async fn test_command_profile_applies_env_and_workdir() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("serve.sh");
        write_test_script(
            &script_path,
            "#!/bin/sh\necho \"var=$ROOKERY_TEST_VAR arg=$1\"\necho \"cwd=$(pwd -P)\"\nexec sleep 300\n",
        );
        let script = script_path.to_str().unwrap().to_string();

        let mut config = make_test_config("", 19020);
        let profile = config.profiles.get_mut("test").unwrap();
        profile.model = String::new();
        profile.command = Some(rookery_core::config::CommandConfig {
            argv: vec![script.clone(), "serve".into()],
            env: [("ROOKERY_TEST_VAR".to_string(), "hello".to_string())].into(),
            workdir: Some(workdir.path().to_path_buf()),
            health_path: "/health".into(),
            startup_timeout_secs: 5,
        });

        let log_buffer = Arc::new(LogBuffer::new(100));
        let pm = ProcessManager::new(log_buffer.clone()).with_backend_type(BackendType::Command);
        let info = pm
            .start(&config, "test")
            .await
            .expect("start should succeed");
        assert_eq!(info.command_line, vec![script, "serve".to_string()]);

        let cwd = std::fs::canonicalize(workdir.path()).unwrap();
        let want_cwd = format!("cwd={}", cwd.display());
        let mut lines = Vec::new();
        for _ in 0..30 {
            lines = log_buffer.last_n(10);
            if lines.iter().any(|l| l.starts_with("cwd=")) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            lines.iter().any(|l| l == "var=hello arg=serve"),
            "{lines:?}"
        );
        assert!(lines.contains(&want_cwd), "{lines:?}");

        // After the script's exec, the PID is `sleep`, not the shell.
        let mut exe = PathBuf::new();
        for _ in 0..30 {
            pm.refresh_exe_path().await;
            exe = pm.process_info().await.unwrap().exe_path;
            if exe.to_string_lossy().contains("sleep") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(exe.to_string_lossy().contains("sleep"), "{exe:?}");

        match pm.to_server_state().await {
            ServerState::Running { backend_type, .. } => {
                assert_eq!(backend_type, BackendType::Command)
            }
            other => panic!("expected Running, got {other:?}"),
        }

        pm.stop().await.unwrap();
    }
}
