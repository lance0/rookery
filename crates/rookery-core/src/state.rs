use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::config::BackendType;
use crate::error::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state")]
#[derive(Default)]
pub enum ServerState {
    #[default]
    Stopped,
    Starting {
        profile: String,
        since: DateTime<Utc>,
    },
    Running {
        profile: String,
        pid: u32,
        port: u16,
        since: DateTime<Utc>,
        #[serde(default)]
        command_line: Vec<String>,
        #[serde(default)]
        exe_path: Option<PathBuf>,
        /// `/proc/<pid>/stat` start time, identifying the process across PID reuse.
        #[serde(default)]
        start_ticks: Option<u64>,
        #[serde(default)]
        backend_type: BackendType,
        #[serde(default)]
        container_id: Option<String>,
    },
    Sleeping {
        profile: String,
        since: DateTime<Utc>,
    },
    Stopping {
        since: DateTime<Utc>,
    },
    /// Tearing down `from` and bringing up `to`. Held for the whole 30s+ swap
    /// so clients stop reporting the old profile as `running` while it isn't.
    Swapping {
        from: Option<String>,
        to: String,
        since: DateTime<Utc>,
    },
    Failed {
        last_error: String,
        profile: String,
        since: DateTime<Utc>,
    },
}

impl ServerState {
    pub fn is_running(&self) -> bool {
        matches!(self, ServerState::Running { .. })
    }

    pub fn is_sleeping(&self) -> bool {
        matches!(self, ServerState::Sleeping { .. })
    }

    pub fn profile_name(&self) -> Option<&str> {
        match self {
            ServerState::Starting { profile, .. }
            | ServerState::Running { profile, .. }
            | ServerState::Sleeping { profile, .. }
            | ServerState::Failed { profile, .. } => Some(profile),
            // The target, not the outgoing one: `to` is what will be serving.
            ServerState::Swapping { to, .. } => Some(to),
            _ => None,
        }
    }

    pub fn pid(&self) -> Option<u32> {
        match self {
            ServerState::Running { pid, .. } => Some(*pid),
            _ => None,
        }
    }
}

/// Persists state to disk so the daemon can reconcile on restart.
pub struct StatePersistence {
    pub path: PathBuf,
}

impl Default for StatePersistence {
    fn default() -> Self {
        Self::new()
    }
}

impl StatePersistence {
    pub fn new() -> Self {
        let path = Self::state_path();
        Self { path }
    }

    pub fn state_path() -> PathBuf {
        if let Some(state_dir) = dirs::state_dir() {
            state_dir.join("rookery").join("state.json")
        } else if let Some(home) = dirs::home_dir() {
            home.join(".local")
                .join("state")
                .join("rookery")
                .join("state.json")
        } else {
            PathBuf::from("/tmp/rookery-state.json")
        }
    }

    pub fn load(&self) -> Result<ServerState> {
        if !self.path.exists() {
            return Ok(ServerState::Stopped);
        }
        let content = std::fs::read_to_string(&self.path)?;
        let state: ServerState = serde_json::from_str(&content)?;
        Ok(state)
    }

    pub fn save(&self, state: &ServerState) -> Result<()> {
        let content = serde_json::to_string_pretty(state)?;
        crate::atomic::write_atomic(&self.path, content.as_bytes())?;
        Ok(())
    }

    /// Check if a previously-running process is still alive and matches expectations.
    pub fn reconcile(&self, state: ServerState) -> ServerState {
        match &state {
            ServerState::Running {
                pid,
                exe_path,
                start_ticks,
                backend_type: BackendType::LlamaServer | BackendType::Command,
                ..
            } => {
                if is_process_alive(*pid, exe_path.as_deref(), *start_ticks) {
                    state
                } else {
                    tracing::warn!(pid, "previous process no longer running, resetting state");
                    ServerState::Stopped
                }
            }
            ServerState::Running {
                container_id,
                backend_type: BackendType::Vllm,
                ..
            } => {
                if container_id
                    .as_deref()
                    .is_some_and(|cid| !cid.trim().is_empty())
                {
                    state
                } else {
                    tracing::warn!("previous vLLM state missing container_id, resetting state");
                    ServerState::Stopped
                }
            }
            ServerState::Running {
                container_id,
                backend_type: BackendType::Sglang,
                ..
            } => {
                if container_id
                    .as_deref()
                    .is_some_and(|cid| !cid.trim().is_empty())
                {
                    state
                } else {
                    tracing::warn!("previous SGLang state missing container_id, resetting state");
                    ServerState::Stopped
                }
            }
            ServerState::Starting { .. }
            | ServerState::Stopping { .. }
            | ServerState::Swapping { .. } => {
                // Transient states on daemon restart mean something went wrong
                ServerState::Stopped
            }
            _ => state,
        }
    }
}

// --- Agent state persistence ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentEntry {
    pub pid: u32,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentState {
    pub agents: HashMap<String, AgentEntry>,
}

pub struct AgentPersistence {
    /// Path to the agents.json file. Public for test construction with tempdir.
    pub path: PathBuf,
}

impl Default for AgentPersistence {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentPersistence {
    pub fn new() -> Self {
        let path = if let Some(state_dir) = dirs::state_dir() {
            state_dir.join("rookery").join("agents.json")
        } else if let Some(home) = dirs::home_dir() {
            home.join(".local")
                .join("state")
                .join("rookery")
                .join("agents.json")
        } else {
            PathBuf::from("/tmp/rookery-agents.json")
        };
        Self { path }
    }

    pub fn load(&self) -> Result<AgentState> {
        if !self.path.exists() {
            return Ok(AgentState::default());
        }
        let content = std::fs::read_to_string(&self.path)?;
        let state: AgentState = serde_json::from_str(&content)?;
        Ok(state)
    }

    pub fn save(&self, state: &AgentState) -> Result<()> {
        let content = serde_json::to_string_pretty(state)?;
        crate::atomic::write_atomic(&self.path, content.as_bytes())?;
        Ok(())
    }

    /// Remove dead agents from persisted state.
    pub fn reconcile(&self, mut state: AgentState) -> AgentState {
        let dead: Vec<String> = state
            .agents
            .iter()
            .filter(|(_name, entry)| !is_process_alive(entry.pid, None, None))
            .map(|(name, _)| name.clone())
            .collect();

        for name in &dead {
            tracing::warn!(agent = %name, "persisted agent no longer running, removing");
            state.agents.remove(name);
        }

        state
    }
}

fn is_process_alive(pid: u32, expected_exe: Option<&Path>, expected_ticks: Option<u64>) -> bool {
    let proc_path = PathBuf::from(format!("/proc/{pid}"));
    if !proc_path.exists() {
        return false;
    }

    // Start ticks are the identity when recorded: a match proves it is the same
    // process (the exe link may legitimately differ, e.g. after an exec wrapper),
    // and a mismatch means a recycled PID even if the executable is identical.
    if let Some(expected) = expected_ticks {
        return process_start_ticks(pid) == Some(expected);
    }

    if let Some(expected) = expected_exe {
        let exe_link = proc_path.join("exe");
        if let Ok(actual) = std::fs::read_link(&exe_link) {
            return actual
                .to_string_lossy()
                .contains(&expected.to_string_lossy().to_string());
        }
    }

    true
}

/// Read `/proc/{pid}/stat` field 22 (process start time in clock ticks).
///
/// Parsing starts after the last `)` because the comm field can contain spaces
/// and parentheses. The token after it is field 3 (state); start time is field
/// 22, i.e. index 19 of the suffix.
fn process_start_ticks(pid: u32) -> Option<u64> {
    let content = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let pos = content.rfind(')')?;
    content[pos + 1..]
        .split_whitespace()
        .nth(19)
        .and_then(|token| token.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_state_serialize_roundtrip() {
        let state = ServerState::Running {
            start_ticks: None,
            profile: "fast".into(),
            pid: 12345,
            port: 8081,
            since: Utc::now(),
            command_line: vec!["llama-server".into(), "-ngl".into(), "99".into()],
            exe_path: Some(PathBuf::from("/usr/bin/llama-server")),
            backend_type: BackendType::LlamaServer,
            container_id: None,
        };

        let json = serde_json::to_string(&state).unwrap();
        let restored: ServerState = serde_json::from_str(&json).unwrap();
        assert!(restored.is_running());
        assert_eq!(restored.pid(), Some(12345));
    }

    #[test]
    fn test_reconcile_dead_process() {
        let persistence = StatePersistence::new();
        let state = ServerState::Running {
            start_ticks: None,
            profile: "fast".into(),
            pid: 999999999, // almost certainly not running
            port: 8081,
            since: Utc::now(),
            command_line: vec![],
            exe_path: None,
            backend_type: BackendType::LlamaServer,
            container_id: None,
        };
        let reconciled = persistence.reconcile(state);
        assert!(matches!(reconciled, ServerState::Stopped));
    }

    // ServerState::Running includes backend_type and container_id
    #[test]
    fn test_running_state_has_backend_type_and_container_id() {
        let state = ServerState::Running {
            start_ticks: None,
            profile: "vllm_prod".into(),
            pid: 0,
            port: 8081,
            since: Utc::now(),
            command_line: vec![],
            exe_path: None,
            backend_type: BackendType::Vllm,
            container_id: Some("abc123def456".into()),
        };

        let json = serde_json::to_string(&state).unwrap();

        // Verify both new fields appear in the JSON
        assert!(
            json.contains("\"backend_type\""),
            "JSON should contain backend_type"
        );
        assert!(json.contains("\"vllm\""), "JSON should contain vllm value");
        assert!(
            json.contains("\"container_id\""),
            "JSON should contain container_id"
        );
        assert!(
            json.contains("abc123def456"),
            "JSON should contain container_id value"
        );

        // Roundtrip
        let restored: ServerState = serde_json::from_str(&json).unwrap();
        match restored {
            ServerState::Running {
                backend_type,
                container_id,
                ..
            } => {
                assert_eq!(backend_type, BackendType::Vllm);
                assert_eq!(container_id.as_deref(), Some("abc123def456"));
            }
            other => panic!("expected Running, got {other:?}"),
        }
    }

    // ServerState backward-compatible deserialization
    #[test]
    fn test_state_backward_compat_no_backend_type() {
        // Simulate old state.json without backend_type or container_id fields
        let old_json = r#"{
            "state": "Running",
            "profile": "fast",
            "pid": 12345,
            "port": 8081,
            "since": "2025-01-01T00:00:00Z",
            "command_line": ["llama-server", "-ngl", "99"],
            "exe_path": "/usr/bin/llama-server"
        }"#;

        let state: ServerState = serde_json::from_str(old_json).unwrap();
        match state {
            ServerState::Running {
                profile,
                pid,
                port,
                backend_type,
                container_id,
                command_line,
                exe_path,
                start_ticks,
                ..
            } => {
                assert_eq!(profile, "fast");
                assert_eq!(pid, 12345);
                assert_eq!(port, 8081);
                // New fields default correctly
                assert_eq!(backend_type, BackendType::LlamaServer);
                assert_eq!(container_id, None);
                assert_eq!(start_ticks, None);
                // Old fields preserved
                assert_eq!(command_line.len(), 3);
                assert_eq!(exe_path, Some(PathBuf::from("/usr/bin/llama-server")));
            }
            other => panic!("expected Running, got {other:?}"),
        }
    }

    // StatePersistence save/load roundtrip with backend metadata
    #[test]
    fn test_state_persistence_roundtrip_with_backend_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let persistence = StatePersistence { path };

        // Save a Running state with Vllm type and container_id
        let state = ServerState::Running {
            start_ticks: None,
            profile: "vllm_prod".into(),
            pid: 0,
            port: 8081,
            since: Utc::now(),
            command_line: vec!["--model".into(), "test/model".into()],
            exe_path: None,
            backend_type: BackendType::Vllm,
            container_id: Some("container-abc-123".into()),
        };

        persistence.save(&state).unwrap();
        let loaded = persistence.load().unwrap();

        match loaded {
            ServerState::Running {
                profile,
                backend_type,
                container_id,
                command_line,
                ..
            } => {
                assert_eq!(profile, "vllm_prod");
                assert_eq!(backend_type, BackendType::Vllm);
                assert_eq!(container_id.as_deref(), Some("container-abc-123"));
                assert_eq!(command_line, vec!["--model", "test/model"]);
            }
            other => panic!("expected Running, got {other:?}"),
        }
    }

    // A wrapper in command_prefix makes /proc/<pid>/exe the wrapper's
    // interpreter, not llama-server. Adoption has to accept whatever that link
    // was at spawn time, and reject a path the process is not running.
    #[test]
    fn test_reconcile_adopts_when_exe_path_matches_proc_exe() {
        let dir = tempfile::tempdir().unwrap();
        let persistence = StatePersistence {
            path: dir.path().join("state.json"),
        };
        let running = |exe: PathBuf| ServerState::Running {
            start_ticks: None,
            profile: "fast".into(),
            pid: std::process::id(),
            port: 8081,
            since: Utc::now(),
            command_line: vec!["/usr/local/bin/wrapper".into(), "llama-server".into()],
            exe_path: Some(exe),
            backend_type: BackendType::LlamaServer,
            container_id: None,
        };

        let own_exe = std::fs::read_link("/proc/self/exe").unwrap();
        assert!(matches!(
            persistence.reconcile(running(own_exe)),
            ServerState::Running { .. }
        ));
        assert!(matches!(
            persistence.reconcile(running(PathBuf::from("/nonexistent/llama-server"))),
            ServerState::Stopped
        ));
    }

    // LAN-3515: a recycled PID can point at an identical executable. The
    // recorded start time is the identity check that catches it.
    #[test]
    fn test_reconcile_mismatched_start_ticks_returns_stopped() {
        let persistence = StatePersistence::new();
        let own_ticks = process_start_ticks(std::process::id()).expect("own start ticks");
        let own_exe = std::fs::read_link("/proc/self/exe").unwrap();
        let running_with = |ticks: u64| ServerState::Running {
            start_ticks: Some(ticks),
            profile: "fast".into(),
            pid: std::process::id(),
            port: 8081,
            since: Utc::now(),
            command_line: vec![],
            exe_path: Some(own_exe.clone()),
            backend_type: BackendType::LlamaServer,
            container_id: None,
        };

        assert!(
            matches!(
                persistence.reconcile(running_with(own_ticks + 1)),
                ServerState::Stopped
            ),
            "a PID whose start time changed must not reconcile as running"
        );
        assert!(
            matches!(
                persistence.reconcile(running_with(own_ticks)),
                ServerState::Running { .. }
            ),
            "matching start ticks must stay Running"
        );
    }

    // Matching start ticks prove identity, so a stale exe path (e.g. recorded
    // before an exec wrapper replaced itself) must not mark the process dead.
    #[test]
    fn test_reconcile_matching_ticks_ignores_exe_mismatch() {
        let persistence = StatePersistence::new();
        let state = ServerState::Running {
            start_ticks: Some(process_start_ticks(std::process::id()).expect("own start ticks")),
            profile: "fast".into(),
            pid: std::process::id(),
            port: 8081,
            since: Utc::now(),
            command_line: vec![],
            exe_path: Some(PathBuf::from("/nonexistent/wrapper")),
            backend_type: BackendType::LlamaServer,
            container_id: None,
        };
        assert!(matches!(
            persistence.reconcile(state),
            ServerState::Running { .. }
        ));
    }

    // Roundtrip with LlamaServer defaults
    #[test]
    fn test_state_persistence_roundtrip_llama_server_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let persistence = StatePersistence { path };

        let state = ServerState::Running {
            start_ticks: None,
            profile: "fast".into(),
            pid: 12345,
            port: 8081,
            since: Utc::now(),
            command_line: vec!["llama-server".into()],
            exe_path: Some(PathBuf::from("/usr/bin/llama-server")),
            backend_type: BackendType::LlamaServer,
            container_id: None,
        };

        persistence.save(&state).unwrap();
        let loaded = persistence.load().unwrap();

        match loaded {
            ServerState::Running {
                pid,
                backend_type,
                container_id,
                ..
            } => {
                assert_eq!(pid, 12345);
                assert_eq!(backend_type, BackendType::LlamaServer);
                assert_eq!(container_id, None);
            }
            other => panic!("expected Running, got {other:?}"),
        }
    }

    // Save/load roundtrip with BackendType::Vllm and container_id='abc123'
    //
    // Explicit test with the exact values from the validation contract:
    // backend_type=Vllm and container_id=Some("abc123").
    #[test]
    fn test_state_persistence_vllm_with_container_id_abc123() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let persistence = StatePersistence { path };

        let since = Utc::now();
        let state = ServerState::Running {
            start_ticks: None,
            profile: "vllm_test".into(),
            pid: 0,
            port: 8081,
            since,
            command_line: vec!["--model".into(), "kaitchup/Qwen3.5-27B-NVFP4".into()],
            exe_path: None,
            backend_type: BackendType::Vllm,
            container_id: Some("abc123".into()),
        };

        // Save
        persistence.save(&state).unwrap();

        // Load and assert both fields are preserved
        let loaded = persistence.load().unwrap();
        match loaded {
            ServerState::Running {
                profile,
                backend_type,
                container_id,
                port,
                ..
            } => {
                assert_eq!(profile, "vllm_test");
                assert_eq!(backend_type, BackendType::Vllm);
                assert_eq!(
                    container_id.as_deref(),
                    Some("abc123"),
                    "container_id must survive save/load roundtrip"
                );
                assert_eq!(port, 8081);
            }
            other => panic!("expected Running, got {other:?}"),
        }
    }

    // reconcile() preserves vLLM state when container identity is present.
    //
    // Runtime verification happens later in daemon startup via the backend trait.
    #[test]
    fn test_reconcile_vllm_with_container_id_preserves_running_state() {
        let persistence = StatePersistence::new();
        let state = ServerState::Running {
            start_ticks: None,
            profile: "vllm_prod".into(),
            pid: 999_999_999, // non-existent PID
            port: 8081,
            since: Utc::now(),
            command_line: vec![],
            exe_path: None,
            backend_type: BackendType::Vllm,
            container_id: Some("abc123".into()),
        };

        let reconciled = persistence.reconcile(state);
        assert!(
            matches!(
                reconciled,
                ServerState::Running {
                    backend_type: BackendType::Vllm,
                    ..
                }
            ),
            "reconcile should preserve vLLM running state for daemon verification, got {reconciled:?}"
        );
    }

    #[test]
    fn test_reconcile_vllm_missing_container_id_returns_stopped() {
        let persistence = StatePersistence::new();
        let state = ServerState::Running {
            start_ticks: None,
            profile: "vllm_prod".into(),
            pid: 0,
            port: 8081,
            since: Utc::now(),
            command_line: vec![],
            exe_path: None,
            backend_type: BackendType::Vllm,
            container_id: None,
        };

        let reconciled = persistence.reconcile(state);
        assert!(matches!(reconciled, ServerState::Stopped));
    }

    // reconcile() preserves SGLang state when container identity is present.
    // SGLang must reconcile exactly like vLLM: a container backend is only
    // unrunnable if the daemon has no container identity to verify.
    #[test]
    fn test_reconcile_sglang_with_container_id_preserves_running_state() {
        let persistence = StatePersistence::new();
        let state = ServerState::Running {
            start_ticks: None,
            profile: "sglang_prod".into(),
            pid: 999_999_999, // non-existent PID
            port: 8081,
            since: Utc::now(),
            command_line: vec![],
            exe_path: None,
            backend_type: BackendType::Sglang,
            container_id: Some("abc123".into()),
        };

        let reconciled = persistence.reconcile(state);
        assert!(
            matches!(
                reconciled,
                ServerState::Running {
                    backend_type: BackendType::Sglang,
                    ..
                }
            ),
            "reconcile should preserve SGLang running state for daemon verification, got {reconciled:?}"
        );
    }

    #[test]
    fn test_reconcile_sglang_missing_container_id_returns_stopped() {
        let persistence = StatePersistence::new();
        let state = ServerState::Running {
            profile: "sglang_prod".into(),
            start_ticks: None,
            pid: 0,
            port: 8081,
            since: Utc::now(),
            command_line: vec![],
            exe_path: None,
            backend_type: BackendType::Sglang,
            container_id: None,
        };

        let reconciled = persistence.reconcile(state);
        assert!(matches!(reconciled, ServerState::Stopped));
    }

    // State persistence edge cases

    #[test]
    fn test_state_persistence_load_missing_file_returns_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent_state.json");
        let persistence = StatePersistence { path };

        let state = persistence.load().unwrap();
        assert!(matches!(state, ServerState::Stopped));
    }

    #[test]
    fn test_profile_name_for_all_server_state_variants() {
        // Stopped → None
        let stopped = ServerState::Stopped;
        assert_eq!(stopped.profile_name(), None);

        // Starting → Some(profile)
        let starting = ServerState::Starting {
            profile: "fast".into(),
            since: Utc::now(),
        };
        assert_eq!(starting.profile_name(), Some("fast"));

        // Running → Some(profile)
        let running = ServerState::Running {
            start_ticks: None,
            profile: "prod".into(),
            pid: 123,
            port: 8081,
            since: Utc::now(),
            command_line: vec![],
            exe_path: None,
            backend_type: BackendType::LlamaServer,
            container_id: None,
        };
        assert_eq!(running.profile_name(), Some("prod"));

        // Stopping → None
        let stopping = ServerState::Stopping { since: Utc::now() };
        assert_eq!(stopping.profile_name(), None);

        // Failed → Some(profile)
        let failed = ServerState::Failed {
            last_error: "crash".into(),
            profile: "broken".into(),
            since: Utc::now(),
        };
        assert_eq!(failed.profile_name(), Some("broken"));
    }

    // LAN-1081: Swapping is transient. It must name the target profile, must
    // not count as running, and must reconcile away on daemon restart —
    // otherwise a daemon killed mid-swap comes back permanently "swapping"
    // and every client that gates on that state stays wedged.
    #[test]
    fn test_swapping_state() {
        let swapping = ServerState::Swapping {
            from: Some("qwen_dense".into()),
            to: "qwen38".into(),
            since: Utc::now(),
        };
        assert_eq!(swapping.profile_name(), Some("qwen38"));
        assert!(!swapping.is_running());
        assert_eq!(swapping.pid(), None);

        let json = serde_json::to_string(&swapping).unwrap();
        assert!(json.contains("\"Swapping\""), "got {json}");
        let restored: ServerState = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.profile_name(), Some("qwen38"));

        let reconciled = StatePersistence::new().reconcile(swapping);
        assert!(matches!(reconciled, ServerState::Stopped));
    }

    #[test]
    fn test_is_running_for_all_variants() {
        assert!(!ServerState::Stopped.is_running());

        assert!(
            !ServerState::Starting {
                profile: "x".into(),
                since: Utc::now(),
            }
            .is_running()
        );

        assert!(
            ServerState::Running {
                start_ticks: None,
                profile: "x".into(),
                pid: 1,
                port: 8081,
                since: Utc::now(),
                command_line: vec![],
                exe_path: None,
                backend_type: BackendType::LlamaServer,
                container_id: None,
            }
            .is_running()
        );

        assert!(!ServerState::Stopping { since: Utc::now() }.is_running());

        assert!(
            !ServerState::Failed {
                last_error: "e".into(),
                profile: "x".into(),
                since: Utc::now(),
            }
            .is_running()
        );
    }

    #[test]
    fn test_agent_persistence_save_load_reconcile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.json");
        let persistence = AgentPersistence { path };

        // Save some agents
        let mut agents = HashMap::new();
        agents.insert(
            "agent1".into(),
            AgentEntry {
                pid: std::process::id(), // our own PID — guaranteed alive
                started_at: Utc::now(),
            },
        );
        agents.insert(
            "agent2".into(),
            AgentEntry {
                pid: 999_999_999, // dead PID
                started_at: Utc::now(),
            },
        );
        let state = AgentState { agents };

        persistence.save(&state).unwrap();

        // Load back
        let loaded = persistence.load().unwrap();
        assert_eq!(loaded.agents.len(), 2);
        assert!(loaded.agents.contains_key("agent1"));
        assert!(loaded.agents.contains_key("agent2"));

        // Reconcile should remove the dead agent
        let reconciled = persistence.reconcile(loaded);
        assert!(
            reconciled.agents.contains_key("agent1"),
            "live agent should be kept"
        );
        assert!(
            !reconciled.agents.contains_key("agent2"),
            "dead agent should be removed"
        );
    }

    #[test]
    fn test_agent_persistence_load_missing_file_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent_agents.json");
        let persistence = AgentPersistence { path };

        let state = persistence.load().unwrap();
        assert!(state.agents.is_empty());
    }
}
