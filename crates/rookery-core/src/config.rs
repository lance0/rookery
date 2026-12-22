use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

// ── Backend type enum ────────────────────────────────────────────────

/// Which inference backend a profile uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendType {
    #[default]
    LlamaServer,
    Vllm,
    Sglang,
    Command,
}

impl std::fmt::Display for BackendType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendType::LlamaServer => write!(f, "llama-server"),
            BackendType::Vllm => write!(f, "vllm"),
            BackendType::Sglang => write!(f, "sglang"),
            BackendType::Command => write!(f, "command"),
        }
    }
}

// ── Backend-specific config structs ──────────────────────────────────

/// llama-server backend configuration (the `[profiles.<name>.llama_server]` sub-table).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LlamaServerConfig {
    #[serde(default = "default_ctx_size")]
    pub ctx_size: u32,

    #[serde(default = "default_threads")]
    pub threads: u8,

    #[serde(default = "default_threads_batch")]
    pub threads_batch: u8,

    #[serde(default = "default_batch_size")]
    pub batch_size: u32,

    #[serde(default = "default_ubatch_size")]
    pub ubatch_size: u32,

    #[serde(default = "default_gpu_layers")]
    pub gpu_layers: i32,

    #[serde(default)]
    pub gpu_index: Option<u32>,

    #[serde(default = "default_cache_type")]
    pub cache_type_k: String,

    #[serde(default = "default_cache_type")]
    pub cache_type_v: String,

    #[serde(default = "default_true")]
    pub flash_attention: bool,

    #[serde(default)]
    pub reasoning_budget: i32,

    #[serde(default)]
    pub chat_template: Option<PathBuf>,

    #[serde(default = "default_temp")]
    pub temp: f32,

    #[serde(default = "default_top_p")]
    pub top_p: f32,

    #[serde(default = "default_top_k")]
    pub top_k: u32,

    #[serde(default)]
    pub min_p: f32,

    #[serde(default)]
    pub extra_args: Vec<String>,

    /// Command placed in front of the llama-server binary, e.g. a wrapper
    /// script: `["/usr/local/bin/wrapper", "--flag"]`. The first element must
    /// be an absolute path. Empty runs llama-server directly.
    #[serde(default)]
    pub command_prefix: Vec<String>,
}

impl Default for LlamaServerConfig {
    fn default() -> Self {
        Self {
            ctx_size: default_ctx_size(),
            threads: default_threads(),
            threads_batch: default_threads_batch(),
            batch_size: default_batch_size(),
            ubatch_size: default_ubatch_size(),
            gpu_layers: default_gpu_layers(),
            gpu_index: None,
            cache_type_k: default_cache_type(),
            cache_type_v: default_cache_type(),
            flash_attention: default_true(),
            reasoning_budget: 0,
            chat_template: None,
            temp: default_temp(),
            top_p: default_top_p(),
            top_k: default_top_k(),
            min_p: 0.0,
            extra_args: Vec::new(),
            command_prefix: Vec::new(),
        }
    }
}

/// vLLM backend configuration (the `[profiles.<name>.vllm]` sub-table).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VllmConfig {
    pub docker_image: String,

    #[serde(default = "default_gpu_memory_utilization")]
    pub gpu_memory_utilization: f64,

    #[serde(default)]
    pub max_num_seqs: Option<u32>,

    #[serde(default)]
    pub max_num_batched_tokens: Option<u32>,

    #[serde(default)]
    pub max_model_len: Option<u64>,

    #[serde(default)]
    pub quantization: Option<String>,

    #[serde(default)]
    pub tool_call_parser: Option<String>,

    #[serde(default)]
    pub kv_cache_dtype: Option<String>,

    #[serde(default)]
    pub extra_args: Vec<String>,
}

fn default_gpu_memory_utilization() -> f64 {
    0.9
}

/// SGLang backend configuration (the `[profiles.<name>.sglang]` sub-table).
///
/// SGLang runs as a Docker container, like vLLM, but via plain `docker run`
/// rather than compose — there is no compose file for it.
///
/// The defaults here are the configuration measured working on a single RTX 5090
/// 32GB (Sep 3 2026): 285.7 tok/s short, 143.5 at 23K, 137,735 usable KV tokens.
/// Two of them are counter-intuitive and load-bearing:
///   * `context_length` 131072, NOT 262144. Asking for more sizes prefill
///     activations and the draft pool for a context that cannot fit, and
///     *starves* the KV cache it is meant to size (measured 1,560 tokens).
///   * `SGLANG_ENABLE_POST_CAPTURE_KV_SIZING` must be "0". It re-sizes KV from
///     memory measured *after* CUDA-graph capture, when almost nothing is left.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SglangConfig {
    pub docker_image: String,

    /// HF repo id or absolute path, resolved inside the container.
    pub model_path: String,

    #[serde(default)]
    pub served_model_name: Option<String>,

    // ── speculative decoding ─────────────────────────────────────────
    #[serde(default)]
    pub speculative_algorithm: Option<String>,

    #[serde(default)]
    pub draft_model_path: Option<String>,

    /// For DFLASH this is the drafter's block_size. SGLang does NOT clamp it: it
    /// logs a warning and rewrites the grouped conv, running out of
    /// distribution. The DFlash paper's own ablation shows 8→16 is already a net
    /// loss, so do not raise it above the checkpoint's block_size.
    #[serde(default)]
    pub speculative_num_draft_tokens: Option<u32>,

    // ── memory / capacity ────────────────────────────────────────────
    #[serde(default)]
    pub mem_fraction_static: Option<f64>,

    #[serde(default)]
    pub context_length: Option<u64>,

    /// Units are GDN *state slots*, not requests or bytes. Setting this
    /// explicitly bypasses `--mamba-full-memory-ratio` and hands all remaining
    /// memory to KV, which is the single biggest lever on a 32GB card.
    #[serde(default)]
    pub max_mamba_cache_size: Option<u32>,

    #[serde(default)]
    pub mamba_ssm_dtype: Option<String>,

    #[serde(default)]
    pub mamba_radix_cache_strategy: Option<String>,

    #[serde(default)]
    pub kv_cache_dtype: Option<String>,

    #[serde(default)]
    pub chunked_prefill_size: Option<u32>,

    #[serde(default)]
    pub cuda_graph_max_bs: Option<u32>,

    /// "disabled" frees ~1 GB and is what makes mem_fraction_static 0.93 safe.
    #[serde(default)]
    pub cuda_graph_backend_prefill: Option<String>,

    #[serde(default)]
    pub max_running_requests: Option<u32>,

    // ── model / serving behaviour ────────────────────────────────────
    #[serde(default)]
    pub attention_backend: Option<String>,

    #[serde(default)]
    pub reasoning_parser: Option<String>,

    #[serde(default)]
    pub tool_call_parser: Option<String>,

    /// Drops the (unquantized, BF16) vision tower and hands that memory to KV.
    /// Emitted as `--json-model-override-args {"language_model_only":true}`.
    /// Multimodal requests are then rejected.
    #[serde(default)]
    pub language_model_only: bool,

    #[serde(default = "default_true")]
    pub trust_remote_code: bool,

    /// Exposes Prometheus `/metrics`, which the dashboard scrapes for KV and
    /// GDN-state-pool utilisation, accept length, and cache hit rate. SGLang
    /// serves nothing useful on /metrics without it. Cheap; on by default.
    #[serde(default = "default_true")]
    pub enable_metrics: bool,

    // ── container plumbing ───────────────────────────────────────────
    /// Host HuggingFace cache, bind-mounted to `/hf` with `HF_HOME` pointed at it.
    ///
    /// Unset resolves at launch to `$HF_HOME`, else `~/.cache/huggingface`.
    /// Set it explicitly only if your models live somewhere else.
    #[serde(default)]
    pub hf_cache: Option<String>,

    #[serde(default = "default_sglang_shm_size")]
    pub shm_size: String,

    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,

    #[serde(default)]
    pub extra_args: Vec<String>,
}

fn default_sglang_shm_size() -> String {
    "16g".to_string()
}

/// Any OpenAI-compatible server run as a local process (the
/// `[profiles.<name>.command]` sub-table).
///
/// `argv` runs verbatim: rookery adds no flags, so the port in `argv` (or in
/// `env`) must match the profile's `port`. The process is supervised exactly
/// like llama-server: logs, CUDA-error detection, SIGTERM then SIGKILL, and
/// adoption after a daemon restart.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandConfig {
    /// Program and arguments. `argv[0]` must be an absolute path.
    pub argv: Vec<String>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<PathBuf>,

    /// Readiness endpoint; any 2xx means ready.
    #[serde(default = "default_health_path")]
    pub health_path: String,

    /// How long to wait for `health_path` to answer after spawning. Generous by
    /// default because loading tens of GB of weights takes minutes.
    #[serde(default = "default_startup_timeout_secs")]
    pub startup_timeout_secs: u64,
}

fn default_health_path() -> String {
    "/health".to_string()
}

fn default_startup_timeout_secs() -> u64 {
    300
}

// ── Config ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Path to the llama-server binary. Optional when only vLLM profiles exist.
    #[serde(default)]
    pub llama_server: PathBuf,

    #[serde(default = "default_profile")]
    pub default_profile: String,

    #[serde(default = "default_listen")]
    pub listen: SocketAddr,

    #[serde(default)]
    pub api_key: Option<String>,

    #[serde(default)]
    pub idle_timeout: Option<u32>,

    /// Automatically start the default profile when the daemon boots.
    #[serde(default)]
    pub auto_start: bool,

    /// Extra directories to scan for downloaded GGUF model files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_dirs: Vec<PathBuf>,

    /// Optional GitHub token for higher API rate limits (5000/hr vs 60/hr).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_token: Option<String>,

    /// Upstream release check interval in seconds. Default 1800 (30 min). 0 disables.
    #[serde(default = "default_release_check_interval")]
    pub release_check_interval: u64,

    #[serde(default)]
    pub models: HashMap<String, Model>,

    #[serde(default)]
    pub profiles: HashMap<String, Profile>,

    #[serde(default)]
    pub agents: HashMap<String, AgentConfig>,
}

fn default_profile() -> String {
    "default".into()
}

fn default_listen() -> SocketAddr {
    "127.0.0.1:3000".parse().unwrap()
}

fn default_release_check_interval() -> u64 {
    1800
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Model {
    pub source: String, // "hf" or "local"

    #[serde(default)]
    pub repo: Option<String>,

    #[serde(default)]
    pub file: Option<String>,

    #[serde(default)]
    pub path: Option<PathBuf>,

    #[serde(default)]
    pub estimated_vram_mb: Option<u32>,
}

// ── Profile ──────────────────────────────────────────────────────────

/// A profile combines a model reference with backend-specific configuration.
///
/// Common fields (`model`, `port`) live directly on the profile.
/// Backend-specific fields live in exactly one sub-table:
///   - `[profiles.<name>.llama_server]` for llama-server
///   - `[profiles.<name>.vllm]` for vLLM
///   - `[profiles.<name>.sglang]` for SGLang
///   - `[profiles.<name>.command]` for any other local server process
///
/// For backward compatibility, legacy flat fields (ctx_size, threads, etc.)
/// are still accepted directly on the profile and treated as LlamaServerConfig.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    // ── Common fields ────────────────────────────────────────────────
    /// Key into `[models.*]`. Optional for command profiles, which bring
    /// their own weights; set it there only to get the VRAM capacity gate.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,

    #[serde(default = "default_port")]
    pub port: u16,

    // ── Backend sub-tables (new format) ──────────────────────────────
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llama_server: Option<LlamaServerConfig>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vllm: Option<VllmConfig>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sglang: Option<SglangConfig>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandConfig>,

    // ── Legacy flat fields (backward compat with old configs) ────────
    // These are only used when no sub-table is present.
    // When llama_server sub-table IS present, these are ignored.
    #[serde(
        default = "default_ctx_size",
        skip_serializing_if = "is_default_ctx_size"
    )]
    pub ctx_size: u32,

    #[serde(default = "default_threads")]
    pub threads: u8,

    #[serde(default = "default_threads_batch")]
    pub threads_batch: u8,

    #[serde(default = "default_batch_size")]
    pub batch_size: u32,

    #[serde(default = "default_ubatch_size")]
    pub ubatch_size: u32,

    #[serde(default = "default_gpu_layers")]
    pub gpu_layers: i32,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_index: Option<u32>,

    #[serde(default = "default_cache_type")]
    pub cache_type_k: String,

    #[serde(default = "default_cache_type")]
    pub cache_type_v: String,

    #[serde(default = "default_true")]
    pub flash_attention: bool,

    #[serde(default)]
    pub reasoning_budget: i32,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_template: Option<PathBuf>,

    #[serde(default = "default_temp")]
    pub temp: f32,

    #[serde(default = "default_top_p")]
    pub top_p: f32,

    #[serde(default = "default_top_k")]
    pub top_k: u32,

    #[serde(default)]
    pub min_p: f32,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
}

impl Profile {
    /// Returns which backend this profile uses.
    ///
    /// - If `command` sub-table is present → `Command`
    /// - If `sglang` sub-table is present → `Sglang`
    /// - If `vllm` sub-table is present → `Vllm`
    /// - If `llama_server` sub-table is present, OR no sub-table (legacy) → `LlamaServer`
    ///
    /// Declaring more than one container backend is a config error; call
    /// [`Profile::validate_backends`] to surface it rather than silently
    /// resolving by precedence.
    pub fn backend_type(&self) -> BackendType {
        if self.command.is_some() {
            BackendType::Command
        } else if self.sglang.is_some() {
            BackendType::Sglang
        } else if self.vllm.is_some() {
            BackendType::Vllm
        } else {
            BackendType::LlamaServer
        }
    }

    /// Rejects profiles declaring two backend sub-tables at once.
    ///
    /// Silently picking one by precedence would start the wrong engine on the
    /// same port, which is the kind of thing you only notice via a confusing
    /// throughput number an hour later.
    pub fn validate_backends(&self, name: &str) -> std::result::Result<(), String> {
        let declared: Vec<&str> = [
            self.llama_server.is_some().then_some("llama_server"),
            self.sglang.is_some().then_some("sglang"),
            self.vllm.is_some().then_some("vllm"),
            self.command.is_some().then_some("command"),
        ]
        .into_iter()
        .flatten()
        .collect();

        if declared.len() > 1 {
            return Err(format!(
                "profile '{name}' declares multiple backend sub-tables ({}); \
                 at most one of llama_server, sglang, vllm or command may be present",
                declared.join(", ")
            ));
        }
        Ok(())
    }

    /// Returns the effective SglangConfig for this profile, if any.
    pub fn sglang_config(&self) -> Option<SglangConfig> {
        self.sglang.clone()
    }

    /// Returns the effective LlamaServerConfig for this profile.
    ///
    /// If an explicit `[llama_server]` sub-table exists, returns it.
    /// Otherwise, constructs one from the legacy flat fields.
    pub fn llama_server_config(&self) -> Option<LlamaServerConfig> {
        if self.vllm.is_some() || self.sglang.is_some() || self.command.is_some() {
            return None;
        }

        if let Some(ref config) = self.llama_server {
            Some(config.clone())
        } else {
            // Legacy flat fields → construct LlamaServerConfig
            Some(LlamaServerConfig {
                ctx_size: self.ctx_size,
                threads: self.threads,
                threads_batch: self.threads_batch,
                batch_size: self.batch_size,
                ubatch_size: self.ubatch_size,
                gpu_layers: self.gpu_layers,
                gpu_index: self.gpu_index,
                cache_type_k: self.cache_type_k.clone(),
                cache_type_v: self.cache_type_v.clone(),
                flash_attention: self.flash_attention,
                reasoning_budget: self.reasoning_budget,
                chat_template: self.chat_template.clone(),
                temp: self.temp,
                top_p: self.top_p,
                top_k: self.top_k,
                min_p: self.min_p,
                extra_args: self.extra_args.clone(),
                command_prefix: Vec::new(),
            })
        }
    }

    /// Returns the effective VllmConfig for this profile, if it's a vLLM profile.
    pub fn vllm_config(&self) -> Option<&VllmConfig> {
        self.vllm.as_ref()
    }

    /// The readiness endpoint to poll. Only command profiles can change it.
    pub fn health_path(&self) -> &str {
        self.command
            .as_ref()
            .map_or("/health", |c| c.health_path.as_str())
    }
}

// ── skip_serializing_if helpers ──────────────────────────────────────

fn is_default_ctx_size(v: &u32) -> bool {
    *v == default_ctx_size()
}

// ── Agent config ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    /// Path to the agent binary/command
    pub command: String,

    /// Arguments to pass when starting the agent
    #[serde(default)]
    pub args: Vec<String>,

    /// Working directory for the agent process
    #[serde(default)]
    pub workdir: Option<PathBuf>,

    /// Environment variables to set for the agent
    #[serde(default)]
    pub env: HashMap<String, String>,

    /// Whether to auto-start this agent when the daemon starts
    #[serde(default)]
    pub auto_start: bool,

    /// Whether to restart the agent when the model is swapped
    #[serde(default = "default_true")]
    pub restart_on_swap: bool,

    /// Whether to auto-restart the agent if it crashes or exits unexpectedly
    #[serde(default)]
    pub restart_on_crash: bool,

    /// Port this agent depends on (e.g. llama-server on 8081). If the server
    /// on this port restarts (down→up transition), the watchdog bounces the agent.
    #[serde(default)]
    pub depends_on_port: Option<u16>,

    /// Seconds to wait after SIGTERM before escalating to SIGKILL.
    ///
    /// The default is deliberately generous: agents commonly checkpoint a large
    /// SQLite WAL on shutdown, and hard-killing mid-checkpoint is how torn pages
    /// happen. Raise it further for an agent with heavy teardown.
    #[serde(default = "default_stop_timeout_secs")]
    pub stop_timeout_secs: u64,

    /// Path to a pyproject.toml or Cargo.toml to extract the agent's version.
    #[serde(default)]
    pub version_file: Option<PathBuf>,

    /// Shell command used to update the agent in place.
    #[serde(default)]
    pub update_command: Option<String>,

    /// Working directory used for the update command. Falls back to `workdir`.
    #[serde(default)]
    pub update_workdir: Option<PathBuf>,

    /// Stderr patterns that trigger a restart (case-insensitive substring match).
    /// Example: ["telegram.error.TimedOut", "ReadTimeout", "CLOSE_WAIT"]
    ///
    /// A single match is NOT enough: three matches within ten minutes are
    /// required before the agent is bounced, because one `ReadTimeout` is a
    /// transient network condition, not a fatal state. Slow-burn failures still
    /// restart as long as they arrive faster than one every ~5 minutes; a
    /// pattern that a wedged agent prints exactly once will not.
    #[serde(default)]
    pub restart_on_error_patterns: Vec<String>,

    /// Directory holding this agent's SQLite databases. Scanned (one level deep)
    /// for `*.db` by the nightly `PRAGMA quick_check`. Falls back to `workdir`;
    /// when neither is set the agent is simply not checked.
    ///
    /// Separate from `workdir` because `workdir` also sets the agent process's
    /// cwd — an agent that stores its databases somewhere other than where it
    /// runs (Hermes runs from anywhere and writes to `~/.hermes`) should not
    /// have to be relocated to get checked.
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
}

// ── Defaults ─────────────────────────────────────────────────────────

fn default_port() -> u16 {
    8081
}
fn default_ctx_size() -> u32 {
    262144
}
fn default_threads() -> u8 {
    4
}
fn default_threads_batch() -> u8 {
    24
}
fn default_batch_size() -> u32 {
    4096
}
fn default_ubatch_size() -> u32 {
    1024
}
fn default_gpu_layers() -> i32 {
    -1
}
fn default_cache_type() -> String {
    "q8_0".into()
}
fn default_true() -> bool {
    true
}
pub fn default_stop_timeout_secs() -> u64 {
    30
}
fn default_temp() -> f32 {
    0.7
}
fn default_top_p() -> f32 {
    0.8
}
fn default_top_k() -> u32 {
    20
}

// ── Config implementation ────────────────────────────────────────────

impl Config {
    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        if !path.exists() {
            return Err(Error::ConfigNotFound(path));
        }
        let content = std::fs::read_to_string(&path)?;
        let config: Config = toml::from_str(&content)?;
        Ok(config)
    }

    pub fn config_path() -> PathBuf {
        if let Some(config_dir) = dirs::config_dir() {
            config_dir.join("rookery").join("config.toml")
        } else {
            PathBuf::from("/etc/rookery/config.toml")
        }
    }

    /// Profiles in display order: the default first, then the rest by name.
    ///
    /// `profiles` is a `HashMap`, so iterating it directly changes order on
    /// every run. Anything that lists profiles for a person should use this.
    pub fn sorted_profiles(&self) -> Vec<(&String, &Profile)> {
        let mut sorted: Vec<_> = self.profiles.iter().collect();
        sorted.sort_by_key(|(name, _)| (**name != self.default_profile, *name));
        sorted
    }

    /// Agents ordered by name, for the same reason as [`Self::sorted_profiles`].
    pub fn sorted_agents(&self) -> Vec<(&String, &AgentConfig)> {
        let mut sorted: Vec<_> = self.agents.iter().collect();
        sorted.sort_by_key(|(name, _)| *name);
        sorted
    }

    /// Returns true if any profile uses llama-server as its backend.
    fn has_llama_server_profiles(&self) -> bool {
        self.profiles
            .values()
            .any(|p| p.backend_type() == BackendType::LlamaServer)
    }

    pub fn validate(&self) -> Result<()> {
        // Only require llama_server binary when there are llama-server profiles
        if self.has_llama_server_profiles() {
            if self.llama_server.as_os_str().is_empty() {
                return Err(Error::ConfigValidation(
                    "llama_server path is required when llama-server profiles exist".into(),
                ));
            }
            if !self.llama_server.exists() {
                return Err(Error::BinaryNotFound(self.llama_server.clone()));
            }
        }

        // Structural checks on each model. resolve_llama_server_command_line()
        // matches on `source` and silently emits no model argument at all when it
        // doesn't recognise it (or when repo/file/path are missing), so a typo like
        // source = "HF" used to validate clean and then fail inside llama.cpp with
        // an opaque error. Fields only — no path.exists(), because an HF cache
        // populates on first start and model dirs can be lazily mounted.
        for (name, model) in &self.models {
            match model.source.as_str() {
                "local" => {
                    if model.path.is_none() {
                        return Err(Error::ConfigValidation(format!(
                            "model '{name}': source = \"local\" requires `path`"
                        )));
                    }
                }
                "hf" => {
                    if model.repo.is_none() {
                        return Err(Error::ConfigValidation(format!(
                            "model '{name}': source = \"hf\" requires `repo`"
                        )));
                    }
                }
                other => {
                    return Err(Error::ConfigValidation(format!(
                        "model '{name}': unknown source '{other}' — must be \"hf\" or \"local\""
                    )));
                }
            }
        }

        for (name, profile) in &self.profiles {
            profile
                .validate_backends(name)
                .map_err(Error::ConfigValidation)?;

            if let Some(cmd) = &profile.command {
                let Some(first) = cmd.argv.first() else {
                    return Err(Error::ConfigValidation(format!(
                        "profile '{name}': command.argv must not be empty"
                    )));
                };
                let path = Path::new(first);
                if !path.is_absolute() || !path.exists() {
                    return Err(Error::ConfigValidation(format!(
                        "profile '{name}': command.argv[0] must be an absolute path to an existing file, got '{first}'"
                    )));
                }
                if !cmd.health_path.starts_with('/') {
                    return Err(Error::ConfigValidation(format!(
                        "profile '{name}': command.health_path must start with '/', got '{}'",
                        cmd.health_path
                    )));
                }
                // A command profile brings its own weights, so a model entry
                // is optional; when named, it must still exist.
                if profile.model.is_empty() {
                    continue;
                }
            }

            if profile.model.is_empty() {
                return Err(Error::ConfigValidation(format!(
                    "profile '{name}' requires `model` (only command profiles may omit it)"
                )));
            }

            let Some(model) = self.models.get(&profile.model) else {
                return Err(Error::InvalidModelRef {
                    profile: name.clone(),
                    model: profile.model.clone(),
                });
            };

            // llama-server needs `-hf <repo>:<file>`; vLLM takes the bare repo and
            // has no file, so `file` is only required on the llama-server side.
            if profile.backend_type() == BackendType::LlamaServer
                && model.source == "hf"
                && model.file.is_none()
            {
                return Err(Error::ConfigValidation(format!(
                    "profile '{name}': model '{}' has source = \"hf\" but no `file` — llama-server needs `-hf <repo>:<file>`",
                    profile.model
                )));
            }

            // The daemon runs under systemd with a minimal PATH, so a bare
            // command name here would fail at spawn time rather than now.
            if let Some(first) = profile
                .llama_server
                .as_ref()
                .and_then(|ls| ls.command_prefix.first())
            {
                let path = Path::new(first);
                if !path.is_absolute() || !path.exists() {
                    return Err(Error::ConfigValidation(format!(
                        "profile '{name}': command_prefix[0] must be an absolute path to an existing file, got '{first}'"
                    )));
                }
            }

            // Validate vLLM-specific fields
            if let Some(ref vllm) = profile.vllm {
                let gpu_mem = vllm.gpu_memory_utilization;
                if gpu_mem <= 0.0 || gpu_mem > 1.0 {
                    return Err(Error::ConfigValidation(format!(
                        "profile '{name}': gpu_memory_utilization must be in (0.0, 1.0], got {gpu_mem}"
                    )));
                }
            }
        }

        if !self.profiles.contains_key(&self.default_profile) {
            return Err(Error::ProfileNotFound(self.default_profile.clone()));
        }

        Ok(())
    }

    pub fn resolve_command_line(&self, profile_name: &str) -> Result<Vec<String>> {
        let profile = self
            .profiles
            .get(profile_name)
            .ok_or_else(|| Error::ProfileNotFound(profile_name.into()))?;

        // A command profile may have no `[models.*]` entry, so look it up only
        // for the backends that build their argv from it.
        let model = || {
            self.models
                .get(&profile.model)
                .ok_or_else(|| Error::ModelNotFound(profile.model.clone()))
        };

        match profile.backend_type() {
            BackendType::LlamaServer => self.resolve_llama_server_command_line(profile, model()?),
            BackendType::Vllm => self.resolve_vllm_command_line(profile, model()?),
            // The SGLang argv is a `docker run` invocation owned by
            // SglangBackend::build_docker_argv, which needs the container
            // plumbing (mounts, env, name) that this signature has no place for.
            // Report the served command rather than fabricating a partial one.
            BackendType::Sglang => {
                model()?;
                Ok(vec![
                    "docker".to_string(),
                    "run".to_string(),
                    profile
                        .sglang
                        .as_ref()
                        .map(|c| c.docker_image.clone())
                        .unwrap_or_default(),
                ])
            }
            // Run verbatim: rookery adds nothing to a command profile's argv.
            BackendType::Command => Ok(profile
                .command
                .as_ref()
                .map(|c| c.argv.clone())
                .unwrap_or_default()),
        }
    }

    /// Build command line for llama-server backend.
    fn resolve_llama_server_command_line(
        &self,
        profile: &Profile,
        model: &Model,
    ) -> Result<Vec<String>> {
        let ls = profile.llama_server_config().unwrap_or_default();

        let mut args = ls.command_prefix.clone();
        args.push(self.llama_server.to_string_lossy().into_owned());

        // Model source
        match model.source.as_str() {
            "hf" => {
                if let (Some(repo), Some(file)) = (&model.repo, &model.file) {
                    args.extend(["-hf".into(), format!("{repo}:{file}")]);
                }
            }
            "local" => {
                if let Some(path) = &model.path {
                    args.extend(["-m".into(), path.to_string_lossy().into_owned()]);
                }
            }
            _ => {}
        }

        // Template
        args.push("--jinja".into());
        if let Some(template) = &ls.chat_template {
            args.extend([
                "--chat-template-file".into(),
                template.to_string_lossy().into_owned(),
            ]);
        }

        // Reasoning
        args.extend(["--reasoning-budget".into(), ls.reasoning_budget.to_string()]);

        // Threading
        args.extend(["--threads".into(), ls.threads.to_string()]);
        args.extend(["--threads-batch".into(), ls.threads_batch.to_string()]);

        // Context and batching
        args.extend(["--ctx-size".into(), ls.ctx_size.to_string()]);
        args.extend(["--batch-size".into(), ls.batch_size.to_string()]);
        args.extend(["--ubatch-size".into(), ls.ubatch_size.to_string()]);

        // KV cache
        args.extend(["--cache-type-k".into(), ls.cache_type_k.clone()]);
        args.extend(["--cache-type-v".into(), ls.cache_type_v.clone()]);

        // Parallelism
        args.extend(["--parallel".into(), "1".into()]);

        // Sampling
        args.extend(["--temp".into(), ls.temp.to_string()]);
        args.extend(["--top-p".into(), ls.top_p.to_string()]);
        args.extend(["--top-k".into(), ls.top_k.to_string()]);
        args.extend(["--min-p".into(), ls.min_p.to_string()]);
        args.extend(["--repeat-penalty".into(), "1.0".into()]);

        // Flash attention
        if ls.flash_attention {
            args.extend(["-fa".into(), "on".into()]);
        }

        // Network
        args.extend(["--port".into(), profile.port.to_string()]);
        args.extend(["--host".into(), "0.0.0.0".into()]);

        // GPU
        let ngl = if ls.gpu_layers < 0 { 99 } else { ls.gpu_layers };
        args.extend(["-ngl".into(), ngl.to_string()]);
        // gpu_index was parsed, serialized and documented as the multi-GPU knob,
        // but emitted nothing — a multi-GPU user setting it silently got GPU 0.
        if let Some(idx) = ls.gpu_index {
            args.extend(["--main-gpu".into(), idx.to_string()]);
        }

        // Extra args passthrough
        args.extend(ls.extra_args.clone());

        Ok(args)
    }

    /// Build command line arguments for vLLM backend (used by compose generation).
    fn resolve_vllm_command_line(&self, profile: &Profile, model: &Model) -> Result<Vec<String>> {
        let vllm = profile
            .vllm
            .as_ref()
            .ok_or_else(|| Error::ConfigValidation("vLLM profile missing vllm sub-table".into()))?;

        let mut args = vec![vllm.docker_image.clone()];

        // Model — vLLM uses the HuggingFace repo ID directly
        if let Some(repo) = &model.repo {
            args.extend(["--model".into(), repo.clone()]);
        }

        // GPU memory
        args.extend([
            "--gpu-memory-utilization".into(),
            vllm.gpu_memory_utilization.to_string(),
        ]);

        // Port (internal container port, always 8000 for vLLM)
        args.extend(["--port".into(), "8000".into()]);

        // Optional vLLM-specific flags
        if let Some(max_seqs) = vllm.max_num_seqs {
            args.extend(["--max-num-seqs".into(), max_seqs.to_string()]);
        }
        if let Some(max_batched) = vllm.max_num_batched_tokens {
            args.extend(["--max-num-batched-tokens".into(), max_batched.to_string()]);
        }
        if let Some(max_len) = vllm.max_model_len {
            args.extend(["--max-model-len".into(), max_len.to_string()]);
        }
        if let Some(ref quant) = vllm.quantization {
            args.extend(["--quantization".into(), quant.clone()]);
        }
        if let Some(ref parser) = vllm.tool_call_parser {
            args.extend(["--tool-call-parser".into(), parser.clone()]);
        }
        if let Some(ref kv_dtype) = vllm.kv_cache_dtype {
            args.extend(["--kv-cache-dtype".into(), kv_dtype.clone()]);
        }

        // Extra args passthrough
        args.extend(vllm.extra_args.clone());

        Ok(args)
    }

    pub fn resolve_profile_name<'a>(&'a self, name: Option<&'a str>) -> &'a str {
        let name = name.unwrap_or(&self.default_profile);
        for (profile_name, profile) in &self.profiles {
            if profile.aliases.iter().any(|a| a == name) {
                return profile_name;
            }
        }
        name
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::config_path())
    }

    pub fn save_to(&self, path: &std::path::Path) -> Result<()> {
        let content = toml::to_string_pretty(self)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Serializing from the struct discards comments and key ordering. These
        // configs are hand-maintained, so keep the previous file recoverable
        // rather than silently destroying it.
        if path.exists() {
            let _ = std::fs::copy(path, path.with_extension("toml.bak"));
        }
        crate::atomic::write_atomic(path, content.as_bytes())?;
        Ok(())
    }
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // Parse llama-server profile with sub-table
    #[test]
    fn test_config_parse_llama_server_subtable() {
        let toml_str = r#"
llama_server = "/usr/local/bin/llama-server"
default_profile = "fast"

[models.qwen35]
source = "hf"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"
file = "UD-Q4_K_XL"
estimated_vram_mb = 25800

[profiles.fast]
model = "qwen35"
port = 8081

[profiles.fast.llama_server]
ctx_size = 131072
threads = 8
threads_batch = 16
batch_size = 2048
ubatch_size = 512
gpu_layers = -1
cache_type_k = "f16"
cache_type_v = "f16"
flash_attention = false
reasoning_budget = 10
chat_template = "/path/to/template.jinja"
temp = 0.5
top_p = 0.9
top_k = 40
min_p = 0.1
extra_args = ["--verbose"]
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let profile = &config.profiles["fast"];

        assert_eq!(profile.backend_type(), BackendType::LlamaServer);
        assert_eq!(profile.port, 8081);
        assert_eq!(profile.model, "qwen35");

        let ls = profile.llama_server_config().unwrap();
        assert_eq!(ls.ctx_size, 131072);
        assert_eq!(ls.threads, 8);
        assert_eq!(ls.threads_batch, 16);
        assert_eq!(ls.batch_size, 2048);
        assert_eq!(ls.ubatch_size, 512);
        assert_eq!(ls.gpu_layers, -1);
        assert_eq!(ls.cache_type_k, "f16");
        assert_eq!(ls.cache_type_v, "f16");
        assert!(!ls.flash_attention);
        assert_eq!(ls.reasoning_budget, 10);
        assert_eq!(
            ls.chat_template,
            Some(PathBuf::from("/path/to/template.jinja"))
        );
        assert_eq!(ls.temp, 0.5);
        assert_eq!(ls.top_p, 0.9);
        assert_eq!(ls.top_k, 40);
        assert_eq!(ls.min_p, 0.1);
        assert_eq!(ls.extra_args, vec!["--verbose".to_string()]);
    }

    // Parse vLLM profile with sub-table
    #[test]
    fn test_config_parse_vllm_subtable() {
        let toml_str = r#"
default_profile = "vllm_prod"

[models.qwen_nvfp4]
source = "hf"
repo = "kaitchup/Qwen3.5-27B-NVFP4"
estimated_vram_mb = 20000

[profiles.vllm_prod]
model = "qwen_nvfp4"
port = 8081

[profiles.vllm_prod.vllm]
docker_image = "vllm/vllm-openai:cu130-nightly"
gpu_memory_utilization = 0.89
max_num_seqs = 4
max_num_batched_tokens = 4096
max_model_len = 234567
quantization = "awq_marlin"
tool_call_parser = "qwen3_coder"
kv_cache_dtype = "fp8"
extra_args = ["--enable-chunked-prefill"]
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let profile = &config.profiles["vllm_prod"];

        assert_eq!(profile.backend_type(), BackendType::Vllm);
        assert_eq!(profile.port, 8081);

        let vllm = profile.vllm_config().unwrap();
        assert_eq!(vllm.docker_image, "vllm/vllm-openai:cu130-nightly");
        assert_eq!(vllm.gpu_memory_utilization, 0.89);
        assert_eq!(vllm.max_num_seqs, Some(4));
        assert_eq!(vllm.max_num_batched_tokens, Some(4096));
        assert_eq!(vllm.max_model_len, Some(234567));
        assert_eq!(vllm.quantization.as_deref(), Some("awq_marlin"));
        assert_eq!(vllm.tool_call_parser.as_deref(), Some("qwen3_coder"));
        assert_eq!(vllm.kv_cache_dtype.as_deref(), Some("fp8"));
        assert_eq!(
            vllm.extra_args,
            vec!["--enable-chunked-prefill".to_string()]
        );
    }

    // Backward compatibility — flat profile defaults to llama-server
    #[test]
    fn test_config_backward_compat_flat_profile() {
        let toml_str = r#"
llama_server = "/usr/local/bin/llama-server"
default_profile = "fast"
listen = "127.0.0.1:3000"

[models.qwen35]
source = "hf"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"
file = "UD-Q4_K_XL"
estimated_vram_mb = 25800

[profiles.fast]
model = "qwen35"
port = 8081
ctx_size = 262144
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let profile = &config.profiles["fast"];

        assert_eq!(profile.backend_type(), BackendType::LlamaServer);
        assert!(profile.llama_server.is_none(), "no explicit sub-table");
        assert!(profile.vllm.is_none());

        // Legacy flat fields should be accessible via llama_server_config()
        let ls = profile.llama_server_config().unwrap();
        assert_eq!(ls.ctx_size, 262144);
        assert_eq!(ls.threads, 4); // default
        assert_eq!(ls.threads_batch, 24); // default
        assert_eq!(ls.batch_size, 4096); // default
        assert_eq!(ls.ubatch_size, 1024); // default
        assert_eq!(ls.gpu_layers, -1); // default
        assert_eq!(ls.cache_type_k, "q8_0"); // default
        assert_eq!(ls.cache_type_v, "q8_0"); // default
        assert!(ls.flash_attention); // default true
        assert_eq!(ls.temp, 0.7); // default
        assert_eq!(ls.top_p, 0.8); // default
        assert_eq!(ls.top_k, 20); // default
        assert_eq!(ls.min_p, 0.0); // default
    }

    // Default values for vLLM sub-table fields
    #[test]
    fn test_config_vllm_defaults() {
        let toml_str = r#"
default_profile = "vllm_min"

[models.test_model]
source = "hf"
repo = "test/model"

[profiles.vllm_min]
model = "test_model"
port = 8081

[profiles.vllm_min.vllm]
docker_image = "vllm/vllm-openai:latest"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let vllm = config.profiles["vllm_min"].vllm_config().unwrap();

        assert_eq!(vllm.docker_image, "vllm/vllm-openai:latest");
        assert_eq!(vllm.gpu_memory_utilization, 0.9); // default
        assert_eq!(vllm.max_num_seqs, None);
        assert_eq!(vllm.max_num_batched_tokens, None);
        assert_eq!(vllm.max_model_len, None);
        assert_eq!(vllm.quantization, None);
        assert_eq!(vllm.tool_call_parser, None);
        assert_eq!(vllm.kv_cache_dtype, None);
        assert!(vllm.extra_args.is_empty());
    }

    // Config with mixed backend profiles parses successfully
    #[test]
    fn test_config_mixed_backends() {
        let toml_str = r#"
llama_server = "/usr/bin/llama-server"
default_profile = "llama_fast"

[models.qwen35]
source = "hf"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"
file = "UD-Q4_K_XL"

[models.qwen_nvfp4]
source = "hf"
repo = "kaitchup/Qwen3.5-27B-NVFP4"

[profiles.llama_fast]
model = "qwen35"
port = 8081

[profiles.llama_fast.llama_server]
ctx_size = 262144
threads = 4

[profiles.vllm_prod]
model = "qwen_nvfp4"
port = 8082

[profiles.vllm_prod.vllm]
docker_image = "vllm/vllm-openai:latest"
gpu_memory_utilization = 0.85
"#;
        let config: Config = toml::from_str(toml_str).unwrap();

        let llama = &config.profiles["llama_fast"];
        assert_eq!(llama.backend_type(), BackendType::LlamaServer);
        assert_eq!(llama.llama_server_config().unwrap().ctx_size, 262144);

        let vllm = &config.profiles["vllm_prod"];
        assert_eq!(vllm.backend_type(), BackendType::Vllm);
        assert_eq!(vllm.vllm_config().unwrap().gpu_memory_utilization, 0.85);
    }

    // vLLM model source — repo without file field
    #[test]
    fn test_config_vllm_model_hf_repo_no_file() {
        let toml_str = r#"
default_profile = "vllm_prod"

[models.qwen_nvfp4]
source = "hf"
repo = "kaitchup/Qwen3.5-27B-NVFP4"

[profiles.vllm_prod]
model = "qwen_nvfp4"
port = 8081

[profiles.vllm_prod.vllm]
docker_image = "vllm/vllm-openai:latest"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let model = &config.models["qwen_nvfp4"];
        assert_eq!(model.source, "hf");
        assert_eq!(model.repo.as_deref(), Some("kaitchup/Qwen3.5-27B-NVFP4"));
        assert!(model.file.is_none(), "vLLM models don't need a file field");

        // Should validate without error
        config.validate().unwrap();
    }

    // A llama-server config whose only defect is the model stanza. The binary
    // check runs first, so tests need a llama_server path that really exists.
    fn llama_config_with_model(bin: &std::path::Path, model_stanza: &str) -> Config {
        toml::from_str(&format!(
            r#"
llama_server = "{}"
default_profile = "fast"

{model_stanza}

[profiles.fast]
model = "m"
port = 8081
ctx_size = 4096
"#,
            bin.display()
        ))
        .unwrap()
    }

    fn prefix_config(bin: &std::path::Path, prefix: Option<&str>) -> Config {
        let prefix_line = prefix
            .map(|p| format!("command_prefix = {p}"))
            .unwrap_or_default();
        toml::from_str(&format!(
            r#"
llama_server = "{}"
default_profile = "fast"

[models.m]
source = "local"
path = "/models/m.gguf"

[profiles.fast]
model = "m"
port = 8081

[profiles.fast.llama_server]
ctx_size = 4096
{prefix_line}
"#,
            bin.display()
        ))
        .unwrap()
    }

    #[test]
    fn test_command_prefix_is_prepended() {
        let bin = tempfile::NamedTempFile::new().unwrap();
        let wrapper = tempfile::NamedTempFile::new().unwrap();
        let prefix = format!(r#"["{}", "--verbose"]"#, wrapper.path().display());
        let config = prefix_config(bin.path(), Some(&prefix));
        config.validate().unwrap();

        let args = config.resolve_command_line("fast").unwrap();
        let bare = prefix_config(bin.path(), None)
            .resolve_command_line("fast")
            .unwrap();
        assert_eq!(args[0], wrapper.path().to_string_lossy());
        assert_eq!(args[1], "--verbose");
        assert_eq!(args[2..], bare[..]);
    }

    #[test]
    fn test_command_prefix_absent_or_empty_leaves_command_unchanged() {
        let bin = tempfile::NamedTempFile::new().unwrap();
        let absent = prefix_config(bin.path(), None)
            .resolve_command_line("fast")
            .unwrap();
        let empty = prefix_config(bin.path(), Some("[]"))
            .resolve_command_line("fast")
            .unwrap();
        assert_eq!(absent[0], bin.path().to_string_lossy());
        assert_eq!(absent, empty);
    }

    #[test]
    fn test_command_prefix_validation_rejects_relative_or_missing() {
        let bin = tempfile::NamedTempFile::new().unwrap();
        for bad in [r#"["wrapper"]"#, r#"["/nonexistent/wrapper"]"#] {
            let msg = prefix_config(bin.path(), Some(bad))
                .validate()
                .unwrap_err()
                .to_string();
            assert!(
                msg.contains("profile 'fast'") && msg.contains("command_prefix"),
                "should name the profile and the key for {bad}: {msg}"
            );
        }
    }

    // A `source` typo used to validate clean and then produce a llama-server
    // command line with no model argument at all.
    #[test]
    fn test_config_validate_rejects_unknown_model_source() {
        let bin = tempfile::NamedTempFile::new().unwrap();
        let config = llama_config_with_model(
            bin.path(),
            r#"
[models.m]
source = "HF"
repo = "test/model"
file = "Q4_K_M.gguf"
"#,
        );
        let msg = config.validate().unwrap_err().to_string();
        assert!(
            msg.contains("model 'm'") && msg.contains("unknown source 'HF'"),
            "should name the model and the bad source: {msg}"
        );
    }

    #[test]
    fn test_config_validate_rejects_local_model_without_path() {
        let bin = tempfile::NamedTempFile::new().unwrap();
        let config = llama_config_with_model(
            bin.path(),
            r#"
[models.m]
source = "local"
"#,
        );
        let msg = config.validate().unwrap_err().to_string();
        assert!(
            msg.contains("model 'm'") && msg.contains("`path`"),
            "should name the model and the missing field: {msg}"
        );
    }

    #[test]
    fn test_config_validate_rejects_hf_model_without_repo() {
        let bin = tempfile::NamedTempFile::new().unwrap();
        let config = llama_config_with_model(
            bin.path(),
            r#"
[models.m]
source = "hf"
file = "Q4_K_M.gguf"
"#,
        );
        let msg = config.validate().unwrap_err().to_string();
        assert!(
            msg.contains("model 'm'") && msg.contains("`repo`"),
            "should name the model and the missing field: {msg}"
        );
    }

    // `file` is required only where it is actually used: `-hf <repo>:<file>`.
    // The vLLM counterpart is test_config_vllm_model_hf_repo_no_file above.
    #[test]
    fn test_config_validate_rejects_hf_model_without_file_for_llama_profile() {
        let bin = tempfile::NamedTempFile::new().unwrap();
        let config = llama_config_with_model(
            bin.path(),
            r#"
[models.m]
source = "hf"
repo = "test/model"
"#,
        );
        let msg = config.validate().unwrap_err().to_string();
        assert!(
            msg.contains("profile 'fast'") && msg.contains("`file`"),
            "should name the profile and the missing field: {msg}"
        );
    }

    // Guard against over-rejection: the shapes the live config actually uses.
    #[test]
    fn test_config_validate_accepts_local_path_and_hf_repo_file() {
        let bin = tempfile::NamedTempFile::new().unwrap();
        llama_config_with_model(
            bin.path(),
            r#"
[models.m]
source = "local"
path = "/models/does-not-need-to-exist.gguf"
"#,
        )
        .validate()
        .unwrap();

        llama_config_with_model(
            bin.path(),
            r#"
[models.m]
source = "hf"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"
file = "UD-Q4_K_XL"
"#,
        )
        .validate()
        .unwrap();
    }

    // Validation rejects profile with both backend sub-tables
    #[test]
    fn test_config_validate_rejects_dual_backend() {
        let toml_str = r#"
llama_server = "/usr/bin/llama-server"
default_profile = "bad"

[models.test]
source = "hf"
repo = "test/model"
file = "test.gguf"

[profiles.bad]
model = "test"
port = 8081

[profiles.bad.llama_server]
ctx_size = 4096

[profiles.bad.vllm]
docker_image = "vllm/vllm-openai:latest"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let err = config.validate().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("multiple backend sub-tables"),
            "error should mention both sub-tables: {msg}"
        );
    }

    // Validation rejects vLLM profile missing docker_image
    #[test]
    fn test_config_validate_rejects_vllm_missing_docker_image() {
        // docker_image is a required field in VllmConfig, so this should fail at parse time
        let toml_str = r#"
default_profile = "bad"

[models.test]
source = "hf"
repo = "test/model"

[profiles.bad]
model = "test"
port = 8081

[profiles.bad.vllm]
gpu_memory_utilization = 0.9
"#;
        let result: std::result::Result<Config, _> = toml::from_str(toml_str);
        assert!(result.is_err(), "should fail: docker_image is required");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("docker_image"),
            "error should mention docker_image: {err}"
        );
    }

    // Validation rejects invalid gpu_memory_utilization range
    #[test]
    fn test_config_validate_gpu_memory_utilization_boundaries() {
        let make_config = |gpu_mem: f64| -> Config {
            Config {
                llama_server: PathBuf::new(),
                default_profile: "v".into(),
                listen: default_listen(),
                api_key: None,
                idle_timeout: None,
                models: HashMap::from([(
                    "m".into(),
                    Model {
                        source: "hf".into(),
                        repo: Some("test/model".into()),
                        file: None,
                        path: None,
                        estimated_vram_mb: None,
                    },
                )]),
                profiles: HashMap::from([(
                    "v".into(),
                    Profile {
                        sglang: None,
                        command: None,
                        model: "m".into(),
                        port: 8081,
                        llama_server: None,
                        vllm: Some(VllmConfig {
                            docker_image: "vllm/vllm-openai:latest".into(),
                            gpu_memory_utilization: gpu_mem,
                            max_num_seqs: None,
                            max_num_batched_tokens: None,
                            max_model_len: None,
                            quantization: None,
                            tool_call_parser: None,
                            kv_cache_dtype: None,
                            extra_args: Vec::new(),
                        }),
                        // Legacy fields (unused for vLLM)
                        ctx_size: default_ctx_size(),
                        threads: default_threads(),
                        threads_batch: default_threads_batch(),
                        batch_size: default_batch_size(),
                        ubatch_size: default_ubatch_size(),
                        gpu_layers: default_gpu_layers(),
                        gpu_index: None,
                        cache_type_k: default_cache_type(),
                        cache_type_v: default_cache_type(),
                        flash_attention: default_true(),
                        reasoning_budget: 0,
                        chat_template: None,
                        temp: default_temp(),
                        top_p: default_top_p(),
                        top_k: default_top_k(),
                        min_p: 0.0,
                        aliases: Vec::new(),
                        extra_args: Vec::new(),
                    },
                )]),
                auto_start: false,
                model_dirs: vec![],
                github_token: None,
                release_check_interval: 0,
                agents: HashMap::new(),
            }
        };

        // 0.0 → reject
        assert!(make_config(0.0).validate().is_err());
        // -0.1 → reject
        assert!(make_config(-0.1).validate().is_err());
        // 1.0 → accept
        assert!(make_config(1.0).validate().is_ok());
        // 1.01 → reject
        assert!(make_config(1.01).validate().is_err());
        // 0.5 → accept
        assert!(make_config(0.5).validate().is_ok());
    }

    // resolve_command_line for vLLM produces Docker command
    #[test]
    fn test_resolve_vllm_command_line() {
        let toml_str = r#"
default_profile = "vllm_prod"

[models.qwen_nvfp4]
source = "hf"
repo = "kaitchup/Qwen3.5-27B-NVFP4"

[profiles.vllm_prod]
model = "qwen_nvfp4"
port = 8081

[profiles.vllm_prod.vllm]
docker_image = "vllm/vllm-openai:cu130-nightly"
gpu_memory_utilization = 0.89
max_num_seqs = 4
max_num_batched_tokens = 4096
max_model_len = 234567
quantization = "awq_marlin"
tool_call_parser = "qwen3_coder"
kv_cache_dtype = "fp8"
extra_args = ["--enable-chunked-prefill"]
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let args = config.resolve_command_line("vllm_prod").unwrap();

        // docker_image should be the first element (matching llama-server binary path convention)
        assert_eq!(
            args[0], "vllm/vllm-openai:cu130-nightly",
            "docker_image should be args[0]"
        );

        // Should contain vLLM-specific args
        assert!(args.contains(&"--model".to_string()));
        assert!(args.contains(&"kaitchup/Qwen3.5-27B-NVFP4".to_string()));
        assert!(args.contains(&"--gpu-memory-utilization".to_string()));
        assert!(args.contains(&"0.89".to_string()));
        assert!(args.contains(&"--port".to_string()));
        assert!(args.contains(&"8000".to_string())); // internal vLLM port
        assert!(args.contains(&"--max-num-seqs".to_string()));
        assert!(args.contains(&"4".to_string()));
        assert!(args.contains(&"--max-num-batched-tokens".to_string()));
        assert!(args.contains(&"--max-model-len".to_string()));
        assert!(args.contains(&"--quantization".to_string()));
        assert!(args.contains(&"awq_marlin".to_string()));
        assert!(args.contains(&"--tool-call-parser".to_string()));
        assert!(args.contains(&"--kv-cache-dtype".to_string()));
        assert!(args.contains(&"--enable-chunked-prefill".to_string()));

        // Should NOT contain llama-server-specific args
        assert!(!args.contains(&"--ctx-size".to_string()));
        assert!(!args.contains(&"--threads".to_string()));
        assert!(!args.contains(&"-ngl".to_string()));
        assert!(!args.contains(&"-fa".to_string()));
        assert!(!args.contains(&"--jinja".to_string()));
    }

    // gpu_index emits --main-gpu, and is omitted when unset
    #[test]
    fn test_gpu_index_emits_main_gpu() {
        let base = r#"
default_profile = "p"

[models.m]
source = "local"
path = "/tmp/model.gguf"

[profiles.p]
model = "m"
port = 8081
"#;
        // Unset (the common single-GPU case) — no flag at all.
        let config: Config = toml::from_str(base).unwrap();
        let args = config.resolve_command_line("p").unwrap();
        assert!(
            !args.contains(&"--main-gpu".to_string()),
            "--main-gpu must not appear when gpu_index is unset"
        );

        // Set — flag present with the right value.
        let with_index = format!("{base}\n[profiles.p.llama_server]\ngpu_index = 1\n");
        let config: Config = toml::from_str(&with_index).unwrap();
        let args = config.resolve_command_line("p").unwrap();
        let pos = args
            .iter()
            .position(|a| a == "--main-gpu")
            .expect("--main-gpu should be emitted when gpu_index is set");
        assert_eq!(args[pos + 1], "1");
    }

    // vLLM command omits optional params when None
    #[test]
    fn test_resolve_vllm_command_line_minimal() {
        let toml_str = r#"
default_profile = "vllm_min"

[models.test_model]
source = "hf"
repo = "test/model"

[profiles.vllm_min]
model = "test_model"
port = 8081

[profiles.vllm_min.vllm]
docker_image = "vllm/vllm-openai:latest"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let args = config.resolve_command_line("vllm_min").unwrap();

        // docker_image should be the first element
        assert_eq!(
            args[0], "vllm/vllm-openai:latest",
            "docker_image should be args[0]"
        );

        assert!(args.contains(&"--model".to_string()));
        assert!(args.contains(&"--gpu-memory-utilization".to_string()));
        assert!(args.contains(&"0.9".to_string())); // default

        // Optional params should be absent
        assert!(!args.contains(&"--max-num-seqs".to_string()));
        assert!(!args.contains(&"--max-num-batched-tokens".to_string()));
        assert!(!args.contains(&"--max-model-len".to_string()));
        assert!(!args.contains(&"--quantization".to_string()));
        assert!(!args.contains(&"--tool-call-parser".to_string()));
        assert!(!args.contains(&"--kv-cache-dtype".to_string()));
    }

    // Config serialization roundtrip preserves all fields
    #[test]
    fn test_config_serialization_roundtrip() {
        // Test with explicit llama_server sub-table
        let toml_str = r#"
llama_server = "/usr/bin/llama-server"
default_profile = "llama_fast"

[models.qwen35]
source = "hf"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"
file = "UD-Q4_K_XL"
estimated_vram_mb = 25800

[models.qwen_nvfp4]
source = "hf"
repo = "kaitchup/Qwen3.5-27B-NVFP4"

[profiles.llama_fast]
model = "qwen35"
port = 8081

[profiles.llama_fast.llama_server]
ctx_size = 131072
threads = 8
threads_batch = 16
flash_attention = true
temp = 0.5

[profiles.vllm_prod]
model = "qwen_nvfp4"
port = 8082

[profiles.vllm_prod.vllm]
docker_image = "vllm/vllm-openai:latest"
gpu_memory_utilization = 0.85
max_num_seqs = 4
quantization = "awq_marlin"
extra_args = ["--enable-chunked-prefill"]
"#;
        let config: Config = toml::from_str(toml_str).unwrap();

        // Serialize and deserialize
        let serialized = toml::to_string_pretty(&config).unwrap();
        let restored: Config = toml::from_str(&serialized).unwrap();

        // Verify llama-server profile roundtrips
        let llama = &restored.profiles["llama_fast"];
        assert_eq!(llama.backend_type(), BackendType::LlamaServer);
        let ls = llama.llama_server.as_ref().unwrap();
        assert_eq!(ls.ctx_size, 131072);
        assert_eq!(ls.threads, 8);
        assert_eq!(ls.threads_batch, 16);
        assert!(ls.flash_attention);
        assert_eq!(ls.temp, 0.5);

        // Verify vLLM profile roundtrips
        let vllm_profile = &restored.profiles["vllm_prod"];
        assert_eq!(vllm_profile.backend_type(), BackendType::Vllm);
        let vllm = vllm_profile.vllm.as_ref().unwrap();
        assert_eq!(vllm.docker_image, "vllm/vllm-openai:latest");
        assert_eq!(vllm.gpu_memory_utilization, 0.85);
        assert_eq!(vllm.max_num_seqs, Some(4));
        assert_eq!(vllm.quantization.as_deref(), Some("awq_marlin"));
        assert_eq!(
            vllm.extra_args,
            vec!["--enable-chunked-prefill".to_string()]
        );

        // Verify models roundtrip
        assert_eq!(
            restored.models["qwen35"].file.as_deref(),
            Some("UD-Q4_K_XL")
        );
        assert_eq!(restored.models["qwen_nvfp4"].file, None);
    }

    // Legacy flat profile roundtrip
    #[test]
    fn test_config_serialization_roundtrip_flat_profile() {
        let toml_str = r#"
llama_server = "/usr/bin/llama-server"
default_profile = "fast"

[models.qwen35]
source = "hf"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"
file = "UD-Q4_K_XL"

[profiles.fast]
model = "qwen35"
port = 8081
ctx_size = 131072
threads = 8
temp = 0.5
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let serialized = toml::to_string_pretty(&config).unwrap();
        let restored: Config = toml::from_str(&serialized).unwrap();

        let profile = &restored.profiles["fast"];
        assert_eq!(profile.backend_type(), BackendType::LlamaServer);

        let ls = profile.llama_server_config().unwrap();
        assert_eq!(ls.ctx_size, 131072);
        assert_eq!(ls.threads, 8);
        assert_eq!(ls.temp, 0.5);
    }

    // config.example.toml parses and contains both backend types
    #[test]
    fn test_config_example_toml_parses() {
        let example_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("config.example.toml");
        let content = std::fs::read_to_string(&example_path)
            .unwrap_or_else(|e| panic!("failed to read config.example.toml: {e}"));

        let config: Config = toml::from_str(&content)
            .unwrap_or_else(|e| panic!("failed to parse config.example.toml: {e}"));

        // Verify it has at least one of each backend type
        let has_llama = config
            .profiles
            .values()
            .any(|p| p.backend_type() == BackendType::LlamaServer);
        let has_vllm = config
            .profiles
            .values()
            .any(|p| p.backend_type() == BackendType::Vllm);

        assert!(
            has_llama,
            "config.example.toml should have a llama-server profile"
        );
        assert!(has_vllm, "config.example.toml should have a vLLM profile");
    }

    // llama_server binary path not required for vLLM-only configs
    #[test]
    fn test_config_vllm_only_no_llama_binary_required() {
        let toml_str = r#"
default_profile = "vllm_only"

[models.test_model]
source = "hf"
repo = "test/model"

[profiles.vllm_only]
model = "test_model"
port = 8081

[profiles.vllm_only.vllm]
docker_image = "vllm/vllm-openai:latest"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        // llama_server field defaults to empty PathBuf, no binary check needed
        assert!(config.llama_server.as_os_str().is_empty());
        config.validate().unwrap(); // should NOT error
    }

    // validate() errors when llama-server profiles exist but path is empty
    #[test]
    fn test_config_validate_llama_empty_path_with_llama_profiles() {
        let toml_str = r#"
default_profile = "fast"

[models.qwen35]
source = "hf"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"
file = "UD-Q4_K_XL"

[profiles.fast]
model = "qwen35"
port = 8081
ctx_size = 262144
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        // llama_server path is empty (omitted from config)
        assert!(config.llama_server.as_os_str().is_empty());
        // Should error because llama-server profiles exist
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, Error::ConfigValidation(ref msg) if msg.contains("llama_server path is required")),
            "should error on empty llama_server path with llama-server profiles: {err}"
        );
    }

    // Config validation checks llama_server binary for llama-server profiles
    #[test]
    fn test_config_validate_llama_binary_required_for_llama_profiles() {
        let toml_str = r#"
llama_server = "/nonexistent/path/to/llama-server"
default_profile = "fast"

[models.qwen35]
source = "hf"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"
file = "UD-Q4_K_XL"

[profiles.fast]
model = "qwen35"
port = 8081
ctx_size = 262144
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, Error::BinaryNotFound(_)),
            "should error on missing llama-server binary: {err}"
        );
    }

    // vLLM-only config with missing binary passes
    #[test]
    fn test_config_validate_vllm_only_missing_binary_passes() {
        let toml_str = r#"
llama_server = "/nonexistent/path/to/llama-server"
default_profile = "vllm_only"

[models.test_model]
source = "hf"
repo = "test/model"

[profiles.vllm_only]
model = "test_model"
port = 8081

[profiles.vllm_only.vllm]
docker_image = "vllm/vllm-openai:latest"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        // No llama-server profiles, so binary check should be skipped
        config.validate().unwrap();
    }

    // === Existing test: backward compat parse
    #[test]
    fn test_parse_config() {
        let toml_str = r#"
llama_server = "/usr/local/bin/llama-server"
default_profile = "fast"
listen = "127.0.0.1:3000"

[models.qwen35]
source = "hf"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"
file = "UD-Q4_K_XL"
estimated_vram_mb = 25800

[profiles.fast]
model = "qwen35"
port = 8081
ctx_size = 262144
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.default_profile, "fast");
        assert_eq!(config.models.len(), 1);
        assert_eq!(config.profiles["fast"].port, 8081);
        assert_eq!(config.profiles["fast"].ctx_size, 262144);
        // Check defaults
        assert_eq!(config.profiles["fast"].threads, 4);
        assert_eq!(config.profiles["fast"].threads_batch, 24);
    }

    // === Existing test: backward compat resolve_command_line
    #[test]
    fn test_resolve_command_line() {
        let toml_str = r#"
llama_server = "/tmp/fake-llama-server"
default_profile = "fast"

[models.qwen35]
source = "hf"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"
file = "UD-Q4_K_XL"

[profiles.fast]
model = "qwen35"
port = 8081
ctx_size = 262144
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let args = config.resolve_command_line("fast").unwrap();
        assert!(args.contains(&"-hf".to_string()));
        assert!(args.contains(&"unsloth/Qwen3.5-35B-A3B-GGUF:UD-Q4_K_XL".to_string()));
        assert!(args.contains(&"--port".to_string()));
        assert!(args.contains(&"8081".to_string()));
        assert!(args.contains(&"--jinja".to_string()));
    }

    // === BackendType serde tests
    #[test]
    fn test_backend_type_serde() {
        // Serialize
        let llama = serde_json::to_string(&BackendType::LlamaServer).unwrap();
        assert_eq!(llama, "\"llama_server\"");
        let vllm = serde_json::to_string(&BackendType::Vllm).unwrap();
        assert_eq!(vllm, "\"vllm\"");

        // Deserialize
        let restored: BackendType = serde_json::from_str("\"llama_server\"").unwrap();
        assert_eq!(restored, BackendType::LlamaServer);
        let restored: BackendType = serde_json::from_str("\"vllm\"").unwrap();
        assert_eq!(restored, BackendType::Vllm);

        // Default
        assert_eq!(BackendType::default(), BackendType::LlamaServer);
    }

    // === BackendType Display
    #[test]
    fn test_backend_type_display() {
        assert_eq!(BackendType::LlamaServer.to_string(), "llama-server");
        assert_eq!(BackendType::Vllm.to_string(), "vllm");
    }

    // Config edge cases

    #[test]
    fn test_config_save_load_roundtrip_via_filesystem() {
        // Write config to a temp file and read it back — does NOT use Config::save()
        // or Config::load() which hardcode XDG paths and can clobber real config.
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        let config = Config {
            llama_server: PathBuf::from("/usr/bin/llama-server"),
            default_profile: "fast".into(),
            listen: "127.0.0.1:3000".parse().unwrap(),
            api_key: Some("rky-test-secret".into()),
            idle_timeout: None,
            models: HashMap::from([(
                "qwen".into(),
                Model {
                    source: "hf".into(),
                    repo: Some("unsloth/Qwen3-8B-GGUF".into()),
                    file: Some("Q4_K_M.gguf".into()),
                    path: None,
                    estimated_vram_mb: Some(5000),
                },
            )]),
            profiles: HashMap::from([(
                "fast".into(),
                Profile {
                    model: "qwen".into(),
                    port: 8081,
                    llama_server: Some(LlamaServerConfig {
                        ctx_size: 131072,
                        ..LlamaServerConfig::default()
                    }),
                    vllm: None,
                    sglang: None,
                    command: None,
                    ctx_size: default_ctx_size(),
                    threads: default_threads(),
                    threads_batch: default_threads_batch(),
                    batch_size: default_batch_size(),
                    ubatch_size: default_ubatch_size(),
                    gpu_layers: default_gpu_layers(),
                    gpu_index: None,
                    cache_type_k: default_cache_type(),
                    cache_type_v: default_cache_type(),
                    flash_attention: default_true(),
                    reasoning_budget: 0,
                    chat_template: None,
                    temp: default_temp(),
                    top_p: default_top_p(),
                    top_k: default_top_k(),
                    min_p: 0.0,
                    aliases: Vec::new(),
                    extra_args: Vec::new(),
                },
            )]),
            auto_start: false,
            model_dirs: vec![],
            github_token: None,
            release_check_interval: 0,
            agents: HashMap::new(),
        };

        // Serialize and write to temp file (same logic as Config::save but safe path)
        let content = toml::to_string_pretty(&config).unwrap();
        std::fs::write(&config_path, &content).unwrap();

        // Read back and deserialize
        let loaded_str = std::fs::read_to_string(&config_path).unwrap();
        let loaded: Config = toml::from_str(&loaded_str).unwrap();

        assert_eq!(loaded.default_profile, "fast");
        assert_eq!(loaded.api_key.as_deref(), Some("rky-test-secret"));
        assert_eq!(loaded.models["qwen"].estimated_vram_mb, Some(5000));
        let ls = loaded.profiles["fast"].llama_server_config().unwrap();
        assert_eq!(ls.ctx_size, 131072);
    }

    #[test]
    fn test_sorted_profiles_and_agents_have_a_stable_order() {
        let config: Config = toml::from_str(
            r#"
            llama_server = "/usr/bin/llama-server"
            default_profile = "mid"

            [models.m]
            source = "hf"
            repo = "test/model"

            [profiles.zeta]
            model = "m"
            port = 8081
            [profiles.mid]
            model = "m"
            port = 8081
            [profiles.beta]
            model = "m"
            port = 8081
            [profiles.alpha]
            model = "m"
            port = 8081

            [agents.zed]
            command = "zed"
            [agents.bot]
            command = "bot"
            [agents.ant]
            command = "ant"
            "#,
        )
        .unwrap();

        let profiles: Vec<&str> = config
            .sorted_profiles()
            .into_iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(profiles, ["mid", "alpha", "beta", "zeta"]);

        let agents: Vec<&str> = config
            .sorted_agents()
            .into_iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(agents, ["ant", "bot", "zed"]);
    }

    #[test]
    fn test_validate_rejects_missing_default_profile() {
        let config = Config {
            llama_server: PathBuf::new(),
            default_profile: "nonexistent_profile".into(),
            listen: "127.0.0.1:3000".parse().unwrap(),
            api_key: None,
            idle_timeout: None,
            models: HashMap::from([(
                "m".into(),
                Model {
                    source: "hf".into(),
                    repo: Some("test/model".into()),
                    file: None,
                    path: None,
                    estimated_vram_mb: None,
                },
            )]),
            profiles: HashMap::from([(
                "existing".into(),
                Profile {
                    sglang: None,
                    command: None,
                    model: "m".into(),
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
                        extra_args: Vec::new(),
                    }),
                    ctx_size: default_ctx_size(),
                    threads: default_threads(),
                    threads_batch: default_threads_batch(),
                    batch_size: default_batch_size(),
                    ubatch_size: default_ubatch_size(),
                    gpu_layers: default_gpu_layers(),
                    gpu_index: None,
                    cache_type_k: default_cache_type(),
                    cache_type_v: default_cache_type(),
                    flash_attention: default_true(),
                    reasoning_budget: 0,
                    chat_template: None,
                    temp: default_temp(),
                    top_p: default_top_p(),
                    top_k: default_top_k(),
                    min_p: 0.0,
                    aliases: Vec::new(),
                    extra_args: Vec::new(),
                },
            )]),
            auto_start: false,
            model_dirs: vec![],
            github_token: None,
            release_check_interval: 0,
            agents: HashMap::new(),
        };

        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ProfileNotFound(ref name) if name == "nonexistent_profile"),
            "should reject missing default_profile: {err}"
        );
    }

    #[test]
    fn test_resolve_profile_name_none_returns_default() {
        let toml_str = r#"
default_profile = "my_default"

[models.m]
source = "hf"
repo = "test/model"

[profiles.my_default]
model = "m"
port = 8081
[profiles.my_default.vllm]
docker_image = "vllm/vllm-openai:latest"

[profiles.other]
model = "m"
port = 8082
[profiles.other.vllm]
docker_image = "vllm/vllm-openai:latest"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.resolve_profile_name(None), "my_default");
        assert_eq!(config.resolve_profile_name(Some("other")), "other");
    }

    #[test]
    fn test_resolve_profile_name_alias() {
        let toml_str = r#"
default_profile = "qwen_fast"

[models.m]
source = "hf"
repo = "test/model"

[profiles.qwen_fast]
model = "m"
port = 8081
aliases = ["fast", "moe"]

[profiles.qwen_dense]
model = "m"
port = 8081
aliases = ["dense", "27b"]
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.resolve_profile_name(Some("fast")), "qwen_fast");
        assert_eq!(config.resolve_profile_name(Some("moe")), "qwen_fast");
        assert_eq!(config.resolve_profile_name(Some("dense")), "qwen_dense");
        assert_eq!(config.resolve_profile_name(Some("27b")), "qwen_dense");
        assert_eq!(config.resolve_profile_name(Some("qwen_fast")), "qwen_fast");
        assert_eq!(
            config.resolve_profile_name(Some("nonexistent")),
            "nonexistent"
        );
        assert_eq!(config.resolve_profile_name(None), "qwen_fast");
    }

    // ── Command backend ──────────────────────────────────────────────

    fn command_config(command_table: &str) -> Config {
        toml::from_str(&format!(
            r#"
default_profile = "native"

[profiles.native]
port = 8090

[profiles.native.command]
{command_table}
"#
        ))
        .unwrap()
    }

    #[test]
    fn test_command_profile_parses_without_a_model_entry() {
        let config = command_config(
            r#"argv = ["/bin/sh", "-c", "exec server"]
env = { PORT = "8090" }
workdir = "/tmp""#,
        );
        config
            .validate()
            .expect("command profile needs no [models.*]");

        let profile = &config.profiles["native"];
        assert_eq!(profile.backend_type(), BackendType::Command);
        assert!(profile.llama_server_config().is_none());
        assert_eq!(profile.health_path(), "/health");
        let cmd = profile.command.as_ref().unwrap();
        assert_eq!(cmd.env["PORT"], "8090");
        assert_eq!(cmd.workdir.as_deref(), Some(Path::new("/tmp")));
        assert_eq!(cmd.startup_timeout_secs, 300);

        assert_eq!(
            config.resolve_command_line("native").unwrap(),
            vec!["/bin/sh", "-c", "exec server"],
            "argv runs verbatim, with nothing added"
        );
    }

    #[test]
    fn test_command_profile_custom_health_path() {
        let config = command_config(
            r#"argv = ["/bin/sh"]
health_path = "/ready"
startup_timeout_secs = 900"#,
        );
        config.validate().unwrap();
        assert_eq!(config.profiles["native"].health_path(), "/ready");

        let bad = command_config(
            r#"argv = ["/bin/sh"]
health_path = "ready""#,
        );
        assert!(
            bad.validate()
                .unwrap_err()
                .to_string()
                .contains("health_path")
        );
    }

    #[test]
    fn test_command_profile_requires_argv() {
        assert!(
            toml::from_str::<Config>(
                "default_profile = \"n\"\n[profiles.n]\n[profiles.n.command]\nenv = {}\n"
            )
            .is_err(),
            "argv is a required field"
        );
        let err = command_config("argv = []").validate().unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "{err}");
    }

    #[test]
    fn test_command_profile_argv0_must_be_absolute_and_exist() {
        for argv0 in ["sh", "/nonexistent/rookery-test-server"] {
            let err = command_config(&format!("argv = [\"{argv0}\", \"serve\"]"))
                .validate()
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("command.argv[0] must be an absolute path to an existing file"),
                "{argv0}: {err}"
            );
        }
    }

    #[test]
    fn test_command_profile_rejects_a_second_backend_subtable() {
        let config: Config = toml::from_str(
            r#"
default_profile = "native"

[profiles.native]
port = 8090

[profiles.native.command]
argv = ["/bin/sh"]

[profiles.native.llama_server]
ctx_size = 4096
"#,
        )
        .unwrap();
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("multiple backend sub-tables"), "{err}");
        assert!(err.contains("llama_server, command"), "{err}");
    }

    #[test]
    fn test_command_profile_named_model_must_exist() {
        let config: Config = toml::from_str(
            r#"
default_profile = "native"

[profiles.native]
model = "missing"
port = 8090

[profiles.native.command]
argv = ["/bin/sh"]
"#,
        )
        .unwrap();
        assert!(matches!(
            config.validate(),
            Err(Error::InvalidModelRef { .. })
        ));
    }

    #[test]
    fn test_non_command_profile_still_requires_model() {
        let config: Config = toml::from_str(
            "default_profile = \"p\"\n[profiles.p]\nport = 8081\n[profiles.p.vllm]\ndocker_image = \"x\"\n",
        )
        .unwrap();
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("profile 'p' requires `model`"),
            "an omitted model must say so, not report unknown model '': {err}"
        );
    }
}
