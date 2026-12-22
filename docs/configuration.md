# Configuration Reference

Config file: `~/.config/rookery/config.toml`

## Validation is a boot gate

**An invalid config no longer boots degraded — the daemon refuses to start.**
`rookeryd` calls `Config::validate()` immediately after loading the file and, on
any error, prints `invalid config: <reason>` plus the config path to stderr and
exits with status 1.

This is a behaviour change. A config with, say, a typo'd `source` or a
`default_profile` naming a profile that does not exist previously started and
then misbehaved silently — a bogus `default_profile` started whichever profile
`HashMap` iteration happened to yield first, and an unrecognised `source` emitted
no model argument at all and failed later inside llama.cpp with an opaque error.
Now it stops at boot with the reason.

The rules enforced:

| Rule | Error when violated |
|---|---|
| Model `source` must be exactly `"hf"` or `"local"` | `unknown source '<x>' — must be "hf" or "local"` |
| `source = "local"` requires `path` | `source = "local" requires \`path\`` |
| `source = "hf"` requires `repo` | `source = "hf" requires \`repo\`` |
| An `hf` model used by a **llama-server** profile also requires `file` | `has source = "hf" but no \`file\` — llama-server needs \`-hf <repo>:<file>\`` |
| Every profile's `model` must name a defined `[models.*]` entry (optional on a `command` profile, but checked when set) | invalid model reference |
| A profile may not declare two backend sub-tables (`llama_server`, `vllm`, `sglang`, `command`) | `declares multiple backend sub-tables` |
| `command.argv` must be non-empty, `argv[0]` an absolute path to an existing file, and `health_path` must start with `/` | reports the offending value |
| vLLM `gpu_memory_utilization` must be in `(0.0, 1.0]` | reports the offending value |
| `default_profile` must name a defined profile | profile not found |
| `llama_server` binary path must be set and exist — **only if** at least one llama-server profile is defined | path required / binary not found |
| `[profiles.<name>.llama_server] command_prefix`, when set, must start with an absolute path to an existing file | reports the offending value |

The `file` requirement is llama-server-only on purpose: vLLM takes the bare repo
and has no GGUF file to name.

Note what is *not* checked: nothing calls `path.exists()` on a model. These are
field-presence checks only, because an HF cache populates on first start and
model directories can be lazily mounted.

Under systemd this failure is bounded rather than a restart loop —
`rookery.service` sets `StartLimitIntervalSec=300` / `StartLimitBurst=5`, so five
failed starts in five minutes puts the unit in `failed` instead of thrashing.
Check `journalctl -u rookery -n 20` for the `invalid config:` line.

Check a config before restarting anything:

```bash
rookery config                   # "config OK: <path>", or the error on stderr + exit 1
rookery config --json            # {"valid": true, "path": ...} / {"valid": false, "error": ...}
```

`POST /api/reload` validates the candidate config the same way and rejects it
without swapping, so a bad edit cannot take down a running daemon — the error
comes back on the response and the running server and agents are left untouched.

## Top-Level

```toml
llama_server = "/path/to/llama-server"    # path to llama-server binary
default_profile = "qwen_fast"              # profile used when no name specified
listen = "127.0.0.1:3000"                 # daemon listen address (loopback-only default)
# api_key = "rky-..."                      # optional shared bearer token, unset/empty disables auth
                                           # generate one with: rookery auth generate
auto_start = true                          # start default profile on daemon boot
idle_timeout = 1800                        # seconds before auto-sleep; 0/omitted disables
model_dirs = ["/mnt/models"]              # extra dirs to scan for model files (optional)
release_check_interval = 1800             # seconds between upstream release checks; 0 disables
# github_token = "ghp_..."               # optional GitHub token for higher rate limits
```

`api_key` is optional. When set, all `/api/*` data routes and the SSE stream require `Authorization: Bearer <key>`. The dashboard HTML shell loads without auth but shows an unlock prompt before fetching data. The CLI automatically reads the key from config.

**Exempt endpoints** (always public): `/api/health`, `/metrics`.

### Security Considerations

- **`listen = "127.0.0.1:..."`** is the secure default. Only bind to `0.0.0.0` if you need LAN access, and always set `api_key` when doing so.
- **SSE query tokens**: The SSE endpoint (`/api/events`) accepts `?token=<key>` because `EventSource` doesn't support custom headers. Query-string tokens may appear in reverse proxy logs, browser history, and HTTP referrer headers. For sensitive deployments, use a reverse proxy that strips or rewrites the query parameter.
- **`/metrics` is always public** when auth is enabled. This is intentional for Prometheus scraping but means GPU stats, server state, and canary health are exposed without auth. If this is a concern, restrict `/metrics` at the reverse proxy level.
- **Agent `update_command`** is executed via `sh -c` and logged to journald. Avoid embedding secrets or tokens directly in the command — use environment variables or credential files instead.
- **TLS**: Rookery does not terminate TLS. For HTTPS, put a reverse proxy (nginx, caddy) in front. Example:
  ```
  # Caddy (automatic HTTPS)
  rookery.local {
      reverse_proxy localhost:3000   # your `listen` address
  }
  ```

`idle_timeout` is daemon-wide. When the active backend has been idle for that many seconds with no inference traffic, Rookery unloads it and transitions to `sleeping`. The next `/api/chat` request wakes the last active profile automatically before proxying.

`model_dirs` adds custom directories to the model scanner. Rookery always scans the HuggingFace hub cache and llama.cpp cache automatically — use `model_dirs` for models stored outside those standard locations.

`release_check_interval` controls how often the daemon polls GitHub for new releases of the running backend's upstream (llama.cpp, SGLang or vLLM). Default is 1800 seconds (30 minutes). Set to 0 to disable. Uses ETag caching to avoid counting against GitHub's rate limit when nothing has changed.

The repo polled follows the **running backend** — `ggml-org/llama.cpp`,
`sgl-project/sglang`, or `vllm-project/vllm`. When nothing is running it falls back
to the default profile's backend, so the panel still describes this machine. Showing
rows for engines you are not running trains you to ignore the panel.

Two things this gets right that are easy to get wrong:

- **Prereleases count.** The check reads `/releases`, not `/releases/latest`. ggml-org
  publishes semver tags as stable *and* `bNNNNN` build tags as prereleases, so
  `/releases/latest` reports a stable tag that can be weeks behind the newest build —
  and on 2026-09-03 advertised `v0.3.0` as "latest" to a box running a build 154
  commits ahead of it.
- **Nightlies are compared by date.** SGLang nightlies report `0.0.0.dev1+g<hash>.d<YYYYMMDD>`,
  where the semver carries no information. The build date is compared against the
  release's publish date instead, so a nightly newer than the latest release reads as
  *ahead* rather than prompting a downgrade.

When the two versions genuinely cannot be compared, the status is **unknown** — never
"up to date". That distinction is the whole point of the field.

`github_token` is optional. Without it, GitHub allows 60 API requests per hour. With a personal access token, the limit is 5000/hr. Polling uses 1 request per interval (one tracked repo). The token only needs public repo read access.

## Models

Define what models are available. Referenced by profiles.

### HuggingFace models (GGUF — for llama-server)

```toml
[models.qwen35]
source = "hf"                              # "hf" (HuggingFace) or "local"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"    # HF repo
file = "UD-Q5_K_XL"                       # quant label (without .gguf)
estimated_vram_mb = 29200                  # for capacity gate (optional)
```

### HuggingFace models (any format — for vLLM)

vLLM supports safetensors, AWQ, GPTQ, NVFP4, and other formats. No `file` field needed — vLLM manages the model inside Docker.

```toml
[models.qwen35_27b_nvfp4]
source = "hf"
repo = "kaitchup/Qwen3.5-27B-NVFP4"
estimated_vram_mb = 20000
```

### Local models

Point directly at a model file on disk (GGUF for llama-server, or any format for vLLM).

```toml
[models.local_model]
source = "local"
path = "/path/to/model.gguf"              # local file path
estimated_vram_mb = 20000
```

## Profiles

Define how to run a model. Multiple profiles can share a model.

```toml
[profiles.qwen_fast]
model = "qwen35"                # references [models.qwen35]
aliases = ["qwen", "fast"]      # optional alternate names for this profile
port = 8081                     # llama-server listen port
ctx_size = 262144               # context window (tokens)
threads = 4                     # CPU threads for inference
threads_batch = 24              # CPU threads for batch processing
batch_size = 4096               # batch size
ubatch_size = 1024              # micro-batch size
gpu_layers = -1                 # -1 = all layers on GPU
gpu_index = 0                   # GPU device index (optional, for multi-GPU setups)
cache_type_k = "q8_0"          # KV cache key quantization
cache_type_v = "q8_0"          # KV cache value quantization
flash_attention = true          # enable flash attention
reasoning_budget = 0            # -1 = unlimited thinking, 0 = disabled
chat_template = "/path/to/template.jinja"  # custom chat template (optional)
temp = 0.7                      # sampling temperature
top_p = 0.8                     # nucleus sampling
top_k = 20                      # top-k sampling
min_p = 0.0                     # min-p sampling
extra_args = ["--no-mmap"]      # additional llama-server args (optional)
```

### Command Prefix

`command_prefix` runs llama-server through another command for one profile,
for example a wrapper script. It goes in the `[profiles.<name>.llama_server]`
sub-table (the legacy flat form does not read it):

```toml
[profiles.qwen_fast.llama_server]
command_prefix = ["/usr/local/bin/wrapper", "--some-flag"]
```

The profile then starts `/usr/local/bin/wrapper --some-flag /path/to/llama-server -m ... --port ...`.
The first element must be an absolute path to an existing file, since the daemon
usually runs under systemd with a minimal `PATH`. An empty or absent prefix runs
llama-server directly.

Rookery signals only the PID it spawned, which is the wrapper. A wrapper that
`exec`s llama-server needs nothing more. A wrapper that keeps llama-server as a
child process must forward `SIGTERM` to it and have it exit within the 10
second stop window, after which rookery sends `SIGKILL` to the wrapper alone.

A wrapper that relays or records requests also sees the inference canary: a
chat completion with the single message `hi` and `max_tokens: 1`, sent every
minute while the server is running. Pass it through, but don't store it as a
real conversation.

### KV Cache Quantization

| Type | Quality | VRAM Usage | Notes |
|------|---------|------------|-------|
| `f16` | Best | Highest | |
| `q8_0` | Near-lossless | ~50% of f16 | **Default.** Recommended for most models |
| `q4_0` | Good | ~25% of f16 | Use when VRAM is tight (e.g., Q6 model weights) |

### Reasoning Budget

| Value | Behavior |
|-------|----------|
| `0` | Thinking disabled (no `<think>` tags) |
| `-1` | Unlimited thinking (model decides) |
| `N` | Cap thinking to N tokens |

## vLLM Backend

Profiles can use vLLM instead of llama-server by adding a `[profiles.<name>.vllm]` sub-table:

```toml
[models.qwen35_27b_nvfp4]
source = "hf"
repo = "kaitchup/Qwen3.5-27B-NVFP4"
estimated_vram_mb = 25800

[profiles.qwen_nvfp4]
model = "qwen35_27b_nvfp4"
port = 8081

[profiles.qwen_nvfp4.vllm]
docker_image = "vllm/vllm-openai:cu130-nightly"   # Docker image
gpu_memory_utilization = 0.89                       # fraction of VRAM to use
max_num_seqs = 4                                    # max concurrent sequences
max_num_batched_tokens = 4096                       # per-batch token budget
max_model_len = 234567                              # max context length
quantization = "awq_marlin"                         # quantization method
tool_call_parser = "qwen3_coder"                    # tool call format parser
kv_cache_dtype = "fp8"                              # KV cache quantization
extra_args = ["--enable-chunked-prefill"]            # additional vLLM flags
```

### Prerequisites for vLLM

- Docker + Docker Compose v2+
- NVIDIA Container Toolkit (`nvidia-container-toolkit`)
- HuggingFace token: set `HF_TOKEN` env var (for gated models)

### How It Works

1. Rookery generates `~/.config/rookery/vllm-compose.yml` from your profile config
2. `rookery start` runs `docker compose up -d` instead of spawning llama-server
3. `rookery stop` runs `docker compose down`
4. Health checks, inference canary, and agent management work identically
5. CUDA errors detected in docker logs trigger the same immediate canary

### Backend Selection

The backend is determined by the profile's sub-table:
- `[profiles.name.llama_server]` → llama-server (default, can also be flat with no sub-table)
- `[profiles.name.vllm]` → vLLM via Docker Compose
- `[profiles.name.sglang]` → SGLang via `docker run`
- `[profiles.name.command]` → any other OpenAI-compatible server, run as a local process

Declaring two of them is a validation error, not a precedence rule: silently
starting the wrong engine on the same port is the kind of thing you notice an
hour later via a confusing throughput number.

```bash
rookery start qwen_fast      # llama-server (has llama_server sub-table)
rookery start qwen_nvfp4     # vLLM (has vllm sub-table)
rookery swap qwen38_sglang   # SGLang; crosses engines on the same port
```

## SGLang Backend

SGLang runs as a Docker container via plain `docker run` — unlike vLLM there is
no compose file, because the whole invocation is described by the sub-table.

```toml
[profiles.qwen38_sglang]
model = "qwen38_27b"       # must name a [models.*] entry; SGLang itself uses model_path
port = 8081

[profiles.qwen38_sglang.sglang]
docker_image = "lmsysorg/sglang:dev-cu12"
model_path = "QUASAR-QAT/Qwen3.8-27B-QUASAR-NVFP4"   # HF repo id or container path
served_model_name = "qwen3.8-27b"
speculative_algorithm = "DFLASH"
draft_model_path = "incoai/Qwen3.8-27B-DFlash2"
speculative_num_draft_tokens = 8
mem_fraction_static = 0.93
context_length = 131072
max_mamba_cache_size = 4
mamba_ssm_dtype = "bfloat16"
mamba_radix_cache_strategy = "extra_buffer_lazy"
kv_cache_dtype = "fp8_e4m3"
attention_backend = "flashinfer"
chunked_prefill_size = 1024
cuda_graph_backend_prefill = "disabled"
max_running_requests = 1
reasoning_parser = "qwen3"
tool_call_parser = "qwen3_coder"
language_model_only = true   # drop the vision tower, hand the memory to KV
enable_metrics = true        # default; the dashboard scrapes /metrics
hf_cache = "/path/to/hf/cache"   # optional; defaults to $HF_HOME, else ~/.cache/huggingface
```

This example leaves `cuda_graph_max_bs` unset. The key passes `--cuda-graph-max-bs`, which
SGLang v0.5.23 removed; on that image it fails at startup with an "ambiguous
option" error, because the flag was split into `--cuda-graph-max-bs-decode` and
`--cuda-graph-max-bs-prefill`. On v0.5.23 and later, leave the key unset and
pass the decode width through `extra_args` instead:

```toml
[profiles.qwen38_sglang.sglang]
extra_args = ["--cuda-graph-max-bs-decode", "1"]
```

Three more keys are accepted: `shm_size` (default `"16g"`, the container's
`/dev/shm`), `trust_remote_code` (default `true`, passes `--trust-remote-code`),
and `extra_args` (appended verbatim to the SGLang command line).

### Settings that are not obvious

Three of these are counter-intuitive and were established by measurement on a
single RTX 5090 32GB. Changing them without re-measuring will cost you context
or throughput.

| setting | why |
|---|---|
| `context_length` **below** the model's native max | Asking for more sizes prefill activations and the draft pool for a context that cannot fit, and **starves the KV cache it is meant to size**. Measured: 262144 yielded 1,560 usable tokens; 131072 yielded 137,735. |
| `cuda_graph_backend_prefill = "disabled"` | Frees ~1 GB and is what makes `mem_fraction_static` 0.93 safe. With the prefill graph enabled, 0.90+ OOMs during capture ([sgl #35777](https://github.com/sgl-project/sglang/issues/35777)). |
| `max_mamba_cache_size` | Units are **GDN state slots**, not requests or bytes. Setting it explicitly bypasses `--mamba-full-memory-ratio` and hands all remaining memory to KV. On a 32GB card the state pool, not KV, is what runs out first. |

`speculative_num_draft_tokens` must match the drafter checkpoint's `block_size`.
SGLang does **not** clamp it — it logs a warning and rewrites the grouped
convolution, running the drafter out of distribution. The DFlash paper's own
ablation shows 8→16 is already a net loss.

`SGLANG_ENABLE_POST_CAPTURE_KV_SIZING=0` is applied automatically. Enabling it
re-sizes the KV pool from memory measured *after* CUDA-graph capture, when
almost nothing is left; it cost 16× the context in testing. Override via
`[profiles.<name>.sglang.env]` only if you know why.

### Prerequisites for SGLang

- Docker with GPU support (`--device nvidia.com/gpu=all` or the `nvidia` runtime)
- The image pulled locally; `docker_image` is not fetched on demand
- The model and any drafter present in `hf_cache`, which is bind-mounted to `/hf`
  with `HF_HOME` pointed at it and `HF_HUB_OFFLINE=1`

### How It Works

`start` builds the `docker run` argv as an argument vector — never a shell
string, because `--json-model-override-args {"language_model_only":true}` must
arrive as one element with its inner quotes intact; a shell strips them and
SGLang dies in `json.loads`. Readiness polls `/health` with a 300 s budget:
weight load plus CUDA-graph capture is routinely 60–90 s, so a
llama-server-tuned timeout would declare a healthy server dead. Logs are tailed
from both stdout and stderr, because SGLang writes its startup and per-batch
lines to stderr.

## Command Backend

Runs any OpenAI-compatible server as a supervised local process: a native
binary, or a wrapper script that `exec`s one. It is handled like llama-server
(log capture, CUDA-error detection on stderr, SIGTERM then SIGKILL after 10 s,
adoption after a daemon restart), so `rookery swap`, the inference canary, idle
sleep, logs and status all work across it.

```toml
[profiles.native]
port = 8090                 # where the server listens; rookery does not pass it
# model = "native_weights"  # optional; name a [models.*] entry with
                            # estimated_vram_mb to get the VRAM capacity gate

[profiles.native.command]
argv = ["/opt/myserver/bin/serve", "--threads", "8"]
env = { MODEL_DIR = "/srv/models/my-model", HOST = "127.0.0.1", PORT = "8090" }
workdir = "/opt/myserver"   # optional; defaults to the daemon's cwd
health_path = "/health"     # default; any 2xx means ready
startup_timeout_secs = 300  # default; how long to wait for health_path
```

| field | default | meaning |
|---|---|---|
| `argv` | required | Program and arguments, run verbatim. `argv[0]` must be an absolute path, because the daemon runs under systemd with a minimal `PATH`. |
| `env` | `{}` | Added to the daemon's environment for this process. |
| `workdir` | none | Working directory for the process. |
| `health_path` | `"/health"` | Polled until it returns 2xx after spawn, and used by the canary's busy check. |
| `startup_timeout_secs` | `300` | Readiness budget. Raise it for weights that take longer to load. |

rookery adds no flags: put the port in `argv` or `env` yourself and keep it
equal to the profile's `port`. The server must serve `/v1/chat/completions`
and `/v1/models`. The canary, `rookery bench` and the dashboard chat read the
model id from `/v1/models`, so no model name needs to be configured.

`start` fails early if the process exits before `health_path` answers, and
stops it if the timeout runs out. If the server only binds its port after it
has loaded weights, a 2xx on `health_path` means ready; if it binds first,
make `health_path` an endpoint that fails until loading finishes.

The canary does not restart a busy server. After llama-server's `/slots` and
SGLang's `/metrics`, it reads `health_path` and treats a JSON body with
`running`, `waiting`, `active_request` or `waiting_requests` set to `true` or
a number above zero as busy, for example
`{"status":"ok","running":true,"waiting":2}` or
`{"status":"ok","active_request":true,"waiting_requests":0}`. The fields must mean
requests in flight and queued: a server that sends `"running": true` to mean
"the process is up" reads as permanently busy, and the canary will never
restart it when it wedges. A server that reports neither is never considered
busy, so a long generation can look like a hang; expose those fields if your
requests run longer than the canary's 10 s timeout. Only command profiles read
`health_path` for this.

Release tracking does not apply: a command profile has no upstream release
feed, so `rookery releases` reports no release data while one is active.

### Worked example: ingine

[ingine](https://github.com/satellitedown/inkling-2-mini-abliterated-ingine) is a
custom CUDA OpenAI-compatible server for a single RTX 5090 (Apache-2.0). It
installs into its own folder and is launched through its wrapper,
`<install dir>/scripts/ingine serve`. The wrapper reads `~/.config/ingine/env`
and environment variables (`HOST`, `PORT`, `INGINE_MODEL_DIR`, `INGINE_CTX`,
`INGINE_EXTRA_ARGS`), then `exec`s the `ingine-serve` binary, so rookery tracks
the real server process rather than a shell.

```toml
[profiles.inkling]
port = 8081

[profiles.inkling.command]
argv = ["/opt/ingine/scripts/ingine", "serve"]
env = { HOST = "127.0.0.1", PORT = "8081" }
workdir = "/opt/ingine"
```

Ingine's default port is 8003. The profile's `env` sets `PORT` for this process,
and environment variables override `~/.config/ingine/env`, so the profile's port
wins. A `PORT` in that file only affects ingine when you run it by hand.

Ingine loads its weights before it answers `/health`, so the default
`health_path` works, and the default 300 s `startup_timeout_secs` is ample. Its
`/health` body looks like this:

```json
{"status":"ok","model":"<id>","waiting":0,"running":false,"max_queue":4}
```

`running` is a boolean and `waiting` a count, which is the shape the canary's
busy check reads, so a busy ingine is not restarted mid-generation. Ingine runs
one request at a time, queues up to 4 more, and returns 503 beyond that. It
serves `/v1/chat/completions` and `/v1/models`, and answers with its own model id
whatever model name the request sends.

## Agents

See [Agent Management](agents.md) for full documentation.

```toml
[agents.my_agent]
command = "/path/to/agent"
args = ["run"]
workdir = "/path/to/agent"      # cwd for the agent process (optional)
env = { LOG_LEVEL = "info" }    # extra environment variables (optional)
auto_start = true
restart_on_swap = true
restart_on_crash = true
depends_on_port = 8081
version_file = "/path/to/pyproject.toml"
update_command = "/path/to/agent update"
update_workdir = "/path/to/agent/repo"
restart_on_error_patterns = ["ConnectionError", "ReadTimeout"]
stop_timeout_secs = 30
data_dir = "/path/to/agent/data"
```

`data_dir` points at the agent's SQLite databases, and it is what enables **both**
database-safety features. Without it (and without a `workdir` to fall back to)
the nightly integrity sweep and the pre-change backups do nothing at all — they
have no root to resolve and are silently skipped. If you take one thing from this
page for an agent with a database, it is: set `data_dir`.

- The directory and its immediate subdirectories are scanned for `*.db` and
  checked once a day with a read-only `PRAGMA quick_check`. Findings are logged
  and exported as `rookery_agent_db_corrupt`; they never restart the agent.
- The same root is where a `VACUUM INTO` copy is written before an update, a swap
  bounce, or a manual `rookery agent stop`.

It is deliberately **not** overloaded onto `workdir`, because `workdir` also sets
the agent process's cwd — coupling "enable integrity checks and backups" to
"relocate the agent" is a footgun. An agent that runs from anywhere and writes to
`~/.hermes` should not have to be moved to get checked. `data_dir` falls back to
`workdir` when unset; omit both and the agent is simply not covered.

See [Agent Management](agents.md#database-integrity-data_dir) for the full
behaviour, including backup retention and disk cost.

`stop_timeout_secs` is how long the daemon waits after `SIGTERM` before escalating
to `SIGKILL`. Default is 30 seconds. Raise it for an agent with heavy shutdown
work — an agent checkpointing a large SQLite WAL that gets hard-killed mid-write
is how torn pages happen. Taking the SIGKILL path is logged at `error` level and
should be treated as an incident.

`restart_on_error_patterns` matches stderr lines (case-insensitive substring).
**A single match is not enough: three matches inside a ten-minute sliding window
are required before the agent is bounced.** One `ReadTimeout` is a transient
network condition, not a fatal state, and restarting a whole agent process over
one multiplies the risk of interrupting a write.

The consequence worth knowing: **a pattern that a wedged agent prints exactly
once will no longer restart it.** A genuinely wedged gateway re-emits its error
every poll cycle and trips the threshold in seconds, and failures arriving as
slowly as one every ~5 minutes still reach it — but a single fatal line does not.
`restart_on_crash` still covers an agent that actually exits. The match counter
lives with the process, so a successful restart starts it at zero, and it is
cleared when it fires.

Restarts through this path use the same exponential backoff as crash restarts.
