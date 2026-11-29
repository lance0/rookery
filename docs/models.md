# Model Management

Rookery supports models from HuggingFace, local files, and Docker-managed formats.

## Model Sources

### HuggingFace (GGUF) — llama-server backend
The most common setup. Rookery downloads GGUF models from HuggingFace via `llama-server -hf`.

```toml
[models.qwen35]
source = "hf"
repo = "unsloth/Qwen3.5-35B-A3B-GGUF"
file = "UD-Q4_K_XL"
estimated_vram_mb = 25800
```

Models are cached in the HuggingFace hub cache (`$HF_HOME/hub/` or `~/.cache/huggingface/hub/`). Set `HF_HOME` in your environment or systemd unit to customize the cache location.

### HuggingFace (any format) — vLLM backend
vLLM supports safetensors, AWQ, GPTQ, NVFP4, and other formats — not just GGUF. Point at any HuggingFace repo and vLLM handles the download inside Docker.

```toml
[models.qwen35_27b_nvfp4]
source = "hf"
repo = "kaitchup/Qwen3.5-27B-NVFP4"
estimated_vram_mb = 20000
```

No `file` field needed — vLLM manages the model lifecycle in its Docker container.

### Local files
Point directly at a model file on disk. Works with any format your backend supports.

```toml
[models.my_local]
source = "local"
path = "/home/user/models/my-model-Q4_K_M.gguf"
estimated_vram_mb = 8000
```

## Model Discovery

Rookery scans multiple locations to find downloaded models:

1. **HuggingFace hub cache** — `$HF_HOME/hub/` or `~/.cache/huggingface/hub/`
2. **llama.cpp cache** — `~/.cache/llama.cpp/`
3. **Custom directories** — via `model_dirs` in config

```toml
# Scan additional directories for model files
model_dirs = ["/mnt/models", "/home/user/gguf-collection"]
```

For the HuggingFace hub cache specifically: a repo can have more than one snapshot on disk (a rollback, a `revision=`-pinned download, or a restored backup all leave old ones behind). Rookery picks the snapshot HF's own `refs/main` file names as current, not whichever snapshot directory happens to be listed first — falling back to the newest by modification time if `refs/main` is missing (a revision-pinned download never writes it). Quants split across multiple shard files report the combined size of all shards, and quant files nested one level into a subdirectory of the snapshot (for example an MTP head shipped alongside the main GGUF) are found too, not just files at the snapshot's top level.

The Models tab in the dashboard and `rookery models list` show all discovered models across all sources.

## CLI

```bash
rookery models search Qwen3.5           # search HuggingFace for GGUF repos
rookery models quants Qwen3.5-27B       # list available quants with sizes + VRAM fit
rookery models recommend Qwen3.5-27B    # best quant for your hardware
rookery models list                     # locally cached models
rookery models pull Qwen3.5-27B         # download best-fit quant
rookery models pull Qwen3.5-27B --quant Q6_K  # download specific quant
rookery models hardware                 # show GPU/CPU/RAM profile
```

Most commands support `--json` for scripting.

## Features

- **Auto-prefix**: bare names like `Qwen3.5-27B` get `unsloth/` prefix and `-GGUF` suffix
- **VRAM-aware recommendations**: considers free VRAM, model size with 15% overhead, and RAM for partial offload
- **Quant preference**: UD variants first (UD-Q4_K_XL > UD-Q4_K_L), then standard (Q8_0 > Q6_K > Q4_K_M)
- **Multi-cache scanner**: finds models in HF hub cache, llama.cpp cache, and custom directories
- **Per-repo download detection**: a cached quant only marks that quant "downloaded" for the repo it was pulled from — the same quant label cached for a different repo (e.g. two Unsloth repos both shipping a `UD-Q6_K_XL`) no longer produces a false positive
- **Resilient downloads**: model pulls use a stall timeout (no bytes for 30s aborts) rather than a fixed total deadline, so a large multi-GB GGUF isn't cut off partway through
- **Atomic, verified pulls**: each file is written to a unique `.part` temp, fsynced, checked against the listed and `Content-Length` sizes, and only then renamed into place. A failed pull removes its temp file, two pulls of the same file are single-flighted, and a sharded quant counts as downloaded only when every shard is present
- **Dashboard**: Models tab has search, quant browser, and one-click download

## API

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/api/models/search?q=query` | GET | Search HuggingFace for GGUF repos |
| `/api/models/quants?repo=name` | GET | List quants with sizes and VRAM fit |
| `/api/models/recommend?repo=name` | GET | VRAM-aware best quant recommendation |
| `/api/models/cached` | GET | All discovered models (HF + llama.cpp + local + custom dirs) |
| `/api/models/pull` | POST | Download `{"repo": "...", "quant": "..."}` |
| `/api/hardware` | GET | Hardware profile (GPU, CPU, RAM) |
