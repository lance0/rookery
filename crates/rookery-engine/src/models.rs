use crate::hardware::{self, HardwareProfile, PerfEstimate};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

// --- Types ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HfRepoInfo {
    pub id: String,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub likes: u64,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HfFileEntry {
    #[serde(rename = "type")]
    pub file_type: String,
    pub path: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuantInfo {
    pub label: String,
    pub files: Vec<QuantFile>,
    pub total_bytes: u64,
    pub is_downloaded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perf_estimate: Option<PerfEstimate>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuantFile {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CachedModel {
    pub repo: String,
    pub quant_label: String,
    pub path: PathBuf,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadProgress {
    pub repo: String,
    pub file: String,
    pub bytes_downloaded: u64,
    pub bytes_total: u64,
    pub done: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuantRecommendation {
    pub label: String,
    pub total_bytes: u64,
    pub perf_estimate: PerfEstimate,
    pub reason: String,
}

// --- Quant preference ordering ---

const QUANT_PREFERENCE: &[&str] = &[
    "UD-Q4_K_XL",
    "UD-Q4_K_L",
    "UD-Q5_K_XL",
    "UD-Q5_K_L",
    "UD-Q6_K_XL",
    "Q8_0",
    "Q6_K_L",
    "Q6_K",
    "Q5_K_L",
    "Q5_K_M",
    "Q5_K_S",
    "Q4_K_L",
    "Q4_K_M",
    "Q4_K_S",
    "IQ4_XS",
    "IQ4_NL",
    "IQ3_M",
    "IQ3_S",
    "IQ3_XXS",
    "Q3_K_L",
    "Q3_K_M",
    "Q3_K_S",
    "IQ2_M",
    "IQ2_S",
    "IQ2_XS",
    "IQ2_XXS",
    "Q2_K",
    "BF16",
    "F16",
    "F32",
];

// --- Known quant patterns for extraction ---

const QUANT_PATTERNS: &[&str] = &[
    "UD-Q4_K_XL",
    "UD-Q4_K_L",
    "UD-Q5_K_XL",
    "UD-Q5_K_L",
    "UD-Q6_K_XL",
    "UD-Q4_K_M",
    "UD-Q4_K_S",
    "UD-Q5_K_M",
    "UD-Q5_K_S",
    "UD-IQ4_XS",
    "UD-IQ2_M",
    "UD-IQ2_S",
    "UD-IQ2_XS",
    "MXFP4_MOE",
    "MXFP4",
    "Q8_0",
    "Q6_K_L",
    "Q6_K",
    "Q5_K_L",
    "Q5_K_M",
    "Q5_K_S",
    "Q4_K_L",
    "Q4_K_M",
    "Q4_K_S",
    "Q4_0",
    "Q3_K_L",
    "Q3_K_M",
    "Q3_K_S",
    "Q2_K_L",
    "Q2_K",
    "Q2_K_S",
    "IQ4_XS",
    "IQ4_NL",
    "IQ3_XXS",
    "IQ3_XS",
    "IQ3_S",
    "IQ3_M",
    "IQ2_XXS",
    "IQ2_XS",
    "IQ2_S",
    "IQ2_M",
    "IQ1_S",
    "IQ1_M",
    "TQ1_0",
    "TQ2_0",
    "BF16",
    "F16",
    "F32",
];

// --- HfClient ---

/// Max gap between body chunks before a download is considered stalled.
const DOWNLOAD_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub struct HfClient {
    /// API calls (search, file listing): small JSON, a 30s total deadline is right.
    client: reqwest::Client,
    /// File downloads: no total deadline — a 25 GB GGUF legitimately takes minutes.
    /// Stalls are bounded by `read_timeout` (gap between bytes) instead.
    download_client: reqwest::Client,
}

impl Default for HfClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HfClient {
    pub fn new() -> Self {
        let ua = format!("rookery/{}", env!("CARGO_PKG_VERSION"));
        let client = reqwest::Client::builder()
            .user_agent(ua.clone())
            .timeout(std::time::Duration::from_secs(30))
            .connect_timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        // `.timeout()` is a *total* deadline that covers the streamed body, so it
        // aborts any download longer than it — deliberately absent here. Raising it
        // would only move the cliff; `read_timeout` bounds "no bytes arrived
        // recently" without bounding "this file is large".
        let download_client = reqwest::Client::builder()
            .user_agent(ua)
            .read_timeout(DOWNLOAD_READ_TIMEOUT)
            .connect_timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            download_client,
        }
    }

    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<HfRepoInfo>, String> {
        let url = format!(
            "https://huggingface.co/api/models?search={}&filter=gguf&sort=downloads&direction=-1&limit={}",
            simple_encode(query),
            limit
        );

        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("HF API request failed: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("HF API returned {}", resp.status()));
        }

        resp.json::<Vec<HfRepoInfo>>()
            .await
            .map_err(|e| format!("failed to parse HF response: {e}"))
    }

    pub async fn list_files(&self, repo: &str) -> Result<Vec<HfFileEntry>, String> {
        let url = format!("https://huggingface.co/api/models/{}/tree/main", repo);

        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("HF API request failed: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!(
                "HF API returned {} for repo '{}'",
                resp.status(),
                repo
            ));
        }

        resp.json::<Vec<HfFileEntry>>()
            .await
            .map_err(|e| format!("failed to parse file listing: {e}"))
    }

    pub async fn download_file(
        &self,
        repo: &str,
        filename: &str,
        dest: &Path,
        expected_size: Option<u64>,
        progress_tx: Option<&tokio::sync::watch::Sender<DownloadProgress>>,
    ) -> Result<(), String> {
        let url = format!("https://huggingface.co/{}/resolve/main/{}", repo, filename);
        self.download_url(&url, repo, filename, dest, expected_size, progress_tx)
            .await
    }

    async fn download_url(
        &self,
        url: &str,
        repo: &str,
        filename: &str,
        dest: &Path,
        expected_size: Option<u64>,
        progress_tx: Option<&tokio::sync::watch::Sender<DownloadProgress>>,
    ) -> Result<(), String> {
        // Unique per attempt: two pulls of the same file can never share a temp
        // file, and the `.part` suffix marks it for the startup sweep.
        let part_path = part_path_for(dest);

        let result = self
            .download_to_part(
                url,
                repo,
                filename,
                dest,
                &part_path,
                expected_size,
                progress_tx,
            )
            .await;
        if let Err(e) = result {
            // Every failure — request, stream, write, verification or rename —
            // must leave no partial behind.
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(e);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_to_part(
        &self,
        url: &str,
        repo: &str,
        filename: &str,
        dest: &Path,
        part_path: &Path,
        expected_size: Option<u64>,
        progress_tx: Option<&tokio::sync::watch::Sender<DownloadProgress>>,
    ) -> Result<(), String> {
        let resp = self
            .download_client
            .get(url)
            .send()
            .await
            .map_err(|e| format!("download request failed: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("download returned {}", resp.status()));
        }

        let content_length = resp.content_length();
        let total = content_length.or(expected_size).unwrap_or(0);

        // Ensure parent directory exists
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create cache dir: {e}"))?;
        }

        let mut file = tokio::fs::File::create(part_path)
            .await
            .map_err(|e| format!("failed to create temp file: {e}"))?;

        let mut downloaded: u64 = 0;
        let mut stream = resp.bytes_stream();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("download stream error: {e}"))?;
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("write error: {e}"))?;
            downloaded += chunk.len() as u64;

            if let Some(tx) = &progress_tx {
                let _ = tx.send(DownloadProgress {
                    repo: repo.to_string(),
                    file: filename.to_string(),
                    bytes_downloaded: downloaded,
                    bytes_total: total,
                    done: false,
                });
            }
        }

        file.flush()
            .await
            .map_err(|e| format!("flush error: {e}"))?;
        // The rename below is only crash-safe once the bytes are on disk.
        file.sync_all()
            .await
            .map_err(|e| format!("sync error: {e}"))?;
        drop(file);

        verify_download_size(expected_size, content_length, downloaded)?;

        // Rename only after verification, then persist the directory entry.
        tokio::fs::rename(part_path, dest)
            .await
            .map_err(|e| format!("rename error: {e}"))?;
        if let Some(parent) = dest.parent() {
            let dir = std::fs::File::open(parent)
                .map_err(|e| format!("failed to open cache dir for sync: {e}"))?;
            dir.sync_all()
                .map_err(|e| format!("cache dir sync error: {e}"))?;
        }

        if let Some(tx) = &progress_tx {
            let _ = tx.send(DownloadProgress {
                repo: repo.to_string(),
                file: filename.to_string(),
                bytes_downloaded: downloaded,
                bytes_total: total,
                done: true,
            });
        }

        Ok(())
    }
}

/// Build a temp path that cannot collide with another attempt at the same
/// destination. PID separates processes, the counter separates attempts within
/// one process, and the timestamp covers PID reuse.
fn part_path_for(dest: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static ATTEMPT: AtomicU64 = AtomicU64::new(0);

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let attempt = ATTEMPT.fetch_add(1, Ordering::Relaxed);
    dest.with_extension(format!(
        "gguf.{}.{}.{}.part",
        std::process::id(),
        nanos,
        attempt
    ))
}

/// Reject a body that does not match the size the listing or the server
/// advertised. A truncated stream often ends without an error, so the byte
/// count is the only evidence the file is whole.
fn verify_download_size(
    expected_size: Option<u64>,
    content_length: Option<u64>,
    downloaded: u64,
) -> Result<(), String> {
    if let Some(expected) = expected_size
        && downloaded != expected
    {
        return Err(format!(
            "size mismatch: listing expected {expected} bytes, got {downloaded}"
        ));
    }
    if let Some(declared) = content_length
        && downloaded != declared
    {
        return Err(format!(
            "size mismatch: server declared {declared} bytes, got {downloaded}"
        ));
    }
    Ok(())
}

// --- Pure functions ---

/// Normalize a repo input: bare names get `unsloth/` prefix,
/// names without `-GGUF` get it appended.
pub fn normalize_repo(input: &str) -> String {
    let mut repo = input.to_string();
    if !repo.contains('/') {
        repo = format!("unsloth/{repo}");
    }
    if !repo.to_uppercase().ends_with("-GGUF") {
        repo = format!("{repo}-GGUF");
    }
    repo
}

/// Extract quant variants from a list of HF file entries.
pub fn extract_quants(files: &[HfFileEntry]) -> Vec<QuantInfo> {
    let mut quant_map: std::collections::HashMap<String, Vec<QuantFile>> =
        std::collections::HashMap::new();

    for file in files {
        if file.file_type != "file" {
            continue;
        }
        let path = &file.path;
        if !path.ends_with(".gguf") {
            continue;
        }
        // Skip vision projectors
        let basename = path.rsplit('/').next().unwrap_or(path);
        if basename.starts_with("mmproj") {
            continue;
        }

        let label = extract_quant_label(basename);

        quant_map.entry(label).or_default().push(QuantFile {
            path: path.clone(),
            size: file.size,
        });
    }

    let mut quants: Vec<QuantInfo> = quant_map
        .into_iter()
        .map(|(label, files)| {
            let total_bytes: u64 = files.iter().map(|f| f.size).sum();
            QuantInfo {
                label,
                files,
                total_bytes,
                is_downloaded: false,
                perf_estimate: None,
            }
        })
        .collect();

    // Sort by preference
    quants.sort_by(|a, b| {
        let a_idx = quant_preference_index(&a.label);
        let b_idx = quant_preference_index(&b.label);
        a_idx.cmp(&b_idx)
    });

    quants
}

/// Extract quant label from a GGUF filename.
fn extract_quant_label(filename: &str) -> String {
    // Remove .gguf extension
    let base = filename.strip_suffix(".gguf").unwrap_or(filename);

    // Remove shard suffix like -00001-of-00003
    let base = if let Some(pos) = base.rfind("-00") {
        // Check if this looks like a shard pattern
        let rest = &base[pos..];
        if rest.contains("-of-") {
            &base[..pos]
        } else {
            base
        }
    } else {
        base
    };

    // Try to match known quant patterns (longest first for correct matching)
    let mut sorted_patterns: Vec<&&str> = QUANT_PATTERNS.iter().collect();
    sorted_patterns.sort_by_key(|b| std::cmp::Reverse(b.len()));

    for pattern in sorted_patterns {
        if base.contains(pattern) {
            return pattern.to_string();
        }
    }

    // Fallback: use the last segment after the last dash
    base.rsplit('-').next().unwrap_or(base).to_string()
}

fn quant_preference_index(label: &str) -> usize {
    QUANT_PREFERENCE
        .iter()
        .position(|&p| p == label)
        .unwrap_or(QUANT_PREFERENCE.len())
}

/// Scan llama.cpp cache, HF hub cache, and optional extra directories for GGUF files.
pub fn scan_cache(extra_dirs: &[PathBuf]) -> Vec<CachedModel> {
    let mut models = Vec::new();

    // 1. Scan llama.cpp cache (~/.cache/llama.cpp/)
    let cache_dir = llama_cache_dir();
    if cache_dir.exists()
        && let Ok(entries) = std::fs::read_dir(&cache_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            if !name.ends_with(".gguf") || name.ends_with(".gguf.part") {
                continue;
            }
            if let Some((repo, quant_label)) = parse_cache_filename(name) {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                models.push(CachedModel {
                    repo,
                    quant_label,
                    path: path.clone(),
                    size_bytes: size,
                });
            }
        }
    }

    // 2. Scan HF hub cache ($HF_HOME/hub/ or ~/.cache/huggingface/hub/)
    scan_hf_hub_cache(&mut models);

    // 3. Scan extra user-configured directories
    for dir in extra_dirs {
        scan_gguf_dir(dir, &mut models);
    }

    models.sort_by(|a, b| a.repo.cmp(&b.repo).then(a.quant_label.cmp(&b.quant_label)));
    models
}

/// Scan a directory (recursively one level) for GGUF files.
fn scan_gguf_dir(dir: &Path, models: &mut Vec<CachedModel>) {
    if !dir.exists() {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // One level of recursion for organized subdirs
            if let Ok(sub_entries) = std::fs::read_dir(&path) {
                for sub in sub_entries.flatten() {
                    maybe_add_gguf(&sub.path(), models);
                }
            }
        } else {
            maybe_add_gguf(&path, models);
        }
    }
}

fn maybe_add_gguf(path: &Path, models: &mut Vec<CachedModel>) {
    let name = match path.file_name().and_then(|n| n.to_str()) {
        Some(n) => n.to_string(),
        None => return,
    };
    if !name.ends_with(".gguf") || name.ends_with(".gguf.part") || name.starts_with("mmproj") {
        return;
    }
    let quant_label = extract_quant_label(name.strip_suffix(".gguf").unwrap_or(&name));
    if !models
        .iter()
        .any(|m| m.quant_label == quant_label && m.path == *path)
    {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        models.push(CachedModel {
            repo: "local".to_string(),
            quant_label,
            path: path.to_path_buf(),
            size_bytes: size,
        });
    }
}

/// Scan the HuggingFace hub cache for GGUF files.
/// Layout: $HF_HOME/hub/models--{owner}--{repo}/snapshots/{hash}/{file}.gguf
fn scan_hf_hub_cache(models: &mut Vec<CachedModel>) {
    let hub_dir = if let Ok(hf_home) = std::env::var("HF_HOME") {
        PathBuf::from(hf_home).join("hub")
    } else if let Some(home) = dirs::home_dir() {
        home.join(".cache").join("huggingface").join("hub")
    } else {
        return;
    };

    scan_hf_hub_dir(&hub_dir, models);
}

fn scan_hf_hub_dir(hub_dir: &Path, models: &mut Vec<CachedModel>) {
    let entries = match std::fs::read_dir(hub_dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let dir_name = match entry.file_name().into_string() {
            Ok(n) => n,
            Err(_) => continue,
        };

        // Format: models--{owner}--{repo}
        if !dir_name.starts_with("models--") {
            continue;
        }

        let repo = dir_name
            .strip_prefix("models--")
            .unwrap()
            .replacen("--", "/", 1);

        let snapshot = match current_snapshot(&entry.path()) {
            Some(s) => s,
            None => continue,
        };

        // Sum shards per quant so this agrees with extract_quants(), which also
        // sums. Recording only the first shard made the two views disagree.
        let mut by_label: std::collections::HashMap<String, (PathBuf, u64)> =
            std::collections::HashMap::new();

        for path in hf_snapshot_gguf_files(&snapshot) {
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };
            let quant_label = extract_quant_label(name.strip_suffix(".gguf").unwrap_or(&name));
            // Follow symlinks to get real file size (HF hub uses symlinks to blobs)
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

            let slot = by_label
                .entry(quant_label)
                .or_insert_with(|| (path.clone(), 0));
            slot.1 += size;
            // Lowest path wins, so a sharded quant reports shard 00001 rather
            // than whichever shard readdir happened to yield first.
            if path < slot.0 {
                slot.0 = path;
            }
        }

        for (quant_label, (path, size_bytes)) in by_label {
            // Deduplicate — don't add if already found from llama.cpp cache
            if !models
                .iter()
                .any(|m| m.repo == repo && m.quant_label == quant_label)
            {
                models.push(CachedModel {
                    repo: repo.clone(),
                    quant_label,
                    path,
                    size_bytes,
                });
            }
        }
    }
}

/// Pick the one snapshot HF itself considers current.
///
/// `refs/main` records the revision the last `main` pull resolved to, which is
/// the truth; mtime only records when a directory was last touched, and a
/// rollback, a `revision=`-pinned download or an rsync/restore all bump the
/// wrong one. Falls back to newest mtime (then greatest name, so equal
/// timestamps still resolve deterministically) when `refs/main` is missing —
/// a revision-pinned download never writes it.
fn current_snapshot(repo_dir: &Path) -> Option<PathBuf> {
    let snapshots = repo_dir.join("snapshots");

    if let Ok(rev) = std::fs::read_to_string(repo_dir.join("refs").join("main")) {
        let pinned = snapshots.join(rev.trim());
        if pinned.is_dir() {
            return Some(pinned);
        }
    }

    std::fs::read_dir(&snapshots)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .max_by_key(|e| (e.metadata().and_then(|m| m.modified()).ok(), e.file_name()))
        .map(|e| e.path())
}

/// GGUF files in a snapshot, including one level of subdirectory — Unsloth
/// ships extras like `MTP/mtp-*.gguf` nested, and a top-level-only scan misses
/// them. ponytail: one level matches HF's actual layouts; deepen only if a repo
/// turns up that nests further.
fn hf_snapshot_gguf_files(snapshot: &Path) -> Vec<PathBuf> {
    fn is_gguf(path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        // Skip vision projectors
        path.is_file() && name.ends_with(".gguf") && !name.starts_with("mmproj")
    }

    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(snapshot) else {
        return out;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Ok(sub_entries) = std::fs::read_dir(&path) {
                out.extend(
                    sub_entries
                        .flatten()
                        .map(|s| s.path())
                        .filter(|p| is_gguf(p)),
                );
            }
        } else if is_gguf(&path) {
            out.push(path);
        }
    }
    out
}

/// Parse a llama.cpp cache filename into (repo, quant_label).
/// Format: `owner_repo_modelname-quant.gguf`
fn parse_cache_filename(filename: &str) -> Option<(String, String)> {
    let base = filename.strip_suffix(".gguf")?;

    // The convention is {owner}_{reponame}_{rest}.gguf
    // First underscore separates owner from repo
    let first_underscore = base.find('_')?;
    let owner = &base[..first_underscore];
    let rest = &base[first_underscore + 1..];

    // Second underscore separates repo from filename
    let second_underscore = rest.find('_')?;
    let repo_name = &rest[..second_underscore];
    let model_file = &rest[second_underscore + 1..];

    let repo = format!("{owner}/{repo_name}");
    let quant_label = extract_quant_label(model_file);

    Some((repo, quant_label))
}

/// Compute the llama.cpp cache path for a given repo and filename.
///
/// The filename comes from a remote file listing, so it is untrusted: reject
/// absolute paths, root/prefix components and `..` traversal, then require the
/// result to stay under the cache root. Legitimate nested paths (`MTP/...`)
/// are still accepted.
pub fn cache_path(repo: &str, filename: &str) -> Result<PathBuf, String> {
    if filename.is_empty() {
        return Err("model filename is empty".into());
    }
    if filename.starts_with(std::path::MAIN_SEPARATOR) {
        return Err(format!("unsafe model path: {filename}"));
    }
    for component in Path::new(filename).components() {
        match component {
            std::path::Component::Normal(_) => {}
            _ => {
                return Err(format!("unsafe model path component in {filename:?}"));
            }
        }
    }

    let cache_dir = llama_cache_dir();
    let joined = cache_dir.join(format!("{}_{}", repo.replace('/', "_"), filename));
    if !joined.starts_with(&cache_dir) {
        return Err(format!("model path escapes cache dir: {filename:?}"));
    }
    Ok(joined)
}

fn simple_encode(s: &str) -> String {
    s.replace('%', "%25")
        .replace(' ', "%20")
        .replace('+', "%2B")
        .replace('&', "%26")
        .replace('=', "%3D")
        .replace('#', "%23")
}

pub fn llama_cache_dir() -> PathBuf {
    if let Some(home) = dirs::home_dir() {
        home.join(".cache").join("llama.cpp")
    } else {
        PathBuf::from("/tmp/llama-cache")
    }
}

/// Remove leftover `*.part` files from interrupted downloads under the
/// llama.cpp cache, including one level of subdirectories (nested quants).
/// A file whose embedded pid belongs to a live process is kept: it may be
/// another daemon's in-progress download. Returns how many files were removed.
pub fn sweep_partials() -> usize {
    sweep_partials_in(&llama_cache_dir())
}

/// Testable form of [`sweep_partials`]: sweep one specific root.
pub fn sweep_partials_in(dir: &Path) -> usize {
    // `file_type()` does not follow symlinks, so neither the recursion nor the
    // delete can reach outside the cache through a link.
    fn sweepable(entry: &std::fs::DirEntry) -> bool {
        let path = entry.path();
        entry.file_type().is_ok_and(|t| t.is_file())
            && path.extension() == Some(std::ffi::OsStr::new("part"))
            && !owner_alive(&path)
    }

    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };

    let mut removed = 0;
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            let Ok(subs) = std::fs::read_dir(entry.path()) else {
                continue;
            };
            for sub in subs.flatten() {
                if sweepable(&sub) && std::fs::remove_file(sub.path()).is_ok() {
                    removed += 1;
                }
            }
        } else if sweepable(&entry) && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Whether the pid in a `<name>.gguf.<pid>.<nanos>.<n>.part` temp name (see
/// [`part_path_for`]) is a live process. Names without a pid are orphans.
fn owner_alive(part: &Path) -> bool {
    let pid = part
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.rsplit('.').nth(2))
        .and_then(|p| p.parse::<i32>().ok())
        .filter(|&p| p > 0);
    pid.is_some_and(|p| {
        // EPERM means the process exists but belongs to someone else.
        matches!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(p), None),
            Ok(()) | Err(nix::errno::Errno::EPERM)
        )
    })
}

/// Free bytes on the filesystem containing `path`, walking up to the nearest
/// existing ancestor. `None` means the filesystem could not be queried, in
/// which case callers should not block the download.
pub fn free_space_bytes(path: &Path) -> Option<u64> {
    let mut current = Some(path);
    while let Some(p) = current {
        if let Ok(stats) = nix::sys::statvfs::statvfs(p) {
            return Some(
                stats
                    .blocks_available()
                    .saturating_mul(stats.fragment_size()),
            );
        }
        current = p.parent();
    }
    None
}

/// Mark quants as downloaded by cross-referencing with the local cache,
/// scoped to `repo` (pass the output of [`normalize_repo`]).
///
/// Quant labels are not unique across repos — every Unsloth repo has a
/// `UD-Q6_K_XL` — so the repo has to be part of the match or one cached model
/// marks every other repo's same-labelled quant as already downloaded.
pub fn mark_downloaded_for_repo(quants: &mut [QuantInfo], extra_dirs: &[PathBuf], repo: &str) {
    mark_downloaded_from(quants, &scan_cache(extra_dirs), Some(repo));
}

/// Repo-blind variant: matches on quant label alone, so any repo's cached
/// `UD-Q6_K_XL` marks every repo's `UD-Q6_K_XL` as downloaded.
///
/// ponytail: kept only so the daemon call site keeps compiling. Delete once
/// `routes.rs` moves to [`mark_downloaded_for_repo`].
pub fn mark_downloaded(quants: &mut [QuantInfo], extra_dirs: &[PathBuf]) {
    mark_downloaded_from(quants, &scan_cache(extra_dirs), None);
}

fn mark_downloaded_from(quants: &mut [QuantInfo], cached: &[CachedModel], repo: Option<&str>) {
    for quant in quants.iter_mut() {
        let matching: Vec<&CachedModel> = cached
            .iter()
            .filter(|c| repo.is_none_or(|r| c.repo == r) && c.quant_label == quant.label)
            .collect();
        // A sharded quant is only complete when every shard is present, which
        // the summed size captures. Do not compare entry counts: the HF hub
        // scan collapses all shards of a label into one entry, while the
        // llama.cpp scan yields one entry per shard.
        let cached_bytes: u64 = matching.iter().map(|c| c.size_bytes).sum();
        quant.is_downloaded = !matching.is_empty() && cached_bytes >= quant.total_bytes;
    }
}

/// Attach performance estimates to each quant.
pub fn attach_estimates(
    quants: &mut [QuantInfo],
    profile: &HardwareProfile,
    vram_free_mb: u64,
    ram_free_mb: u64,
) {
    for quant in quants.iter_mut() {
        let model_size_mb = quant.total_bytes / (1024 * 1024);
        quant.perf_estimate = Some(hardware::estimate_performance(
            profile,
            model_size_mb,
            vram_free_mb,
            ram_free_mb,
        ));
    }
}

/// Recommend the best quant for the user's hardware.
pub fn recommend_quant(
    quants: &[QuantInfo],
    profile: &HardwareProfile,
    vram_free_mb: u64,
    ram_free_mb: u64,
) -> Option<QuantRecommendation> {
    // Find the best quant that fits fully in GPU
    let best_full_gpu = quants.iter().find(|q| {
        let model_mb = q.total_bytes / (1024 * 1024);
        let needed = (model_mb as f64 * 1.15) as u64;
        vram_free_mb >= needed
    });

    if let Some(q) = best_full_gpu {
        let model_mb = q.total_bytes / (1024 * 1024);
        let est = hardware::estimate_performance(profile, model_mb, vram_free_mb, ram_free_mb);
        return Some(QuantRecommendation {
            label: q.label.clone(),
            total_bytes: q.total_bytes,
            perf_estimate: est,
            reason: format!(
                "best quality that fits fully in GPU ({:.1}GB model, {:.1}GB VRAM free)",
                q.total_bytes as f64 / 1_073_741_824.0,
                vram_free_mb as f64 / 1024.0
            ),
        });
    }

    // Fallback: find one that fits with partial offload
    let best_partial = quants.iter().find(|q| {
        let model_mb = q.total_bytes / (1024 * 1024);
        let needed = (model_mb as f64 * 1.15) as u64;
        vram_free_mb + ram_free_mb >= needed
    });

    if let Some(q) = best_partial {
        let model_mb = q.total_bytes / (1024 * 1024);
        let est = hardware::estimate_performance(profile, model_mb, vram_free_mb, ram_free_mb);
        return Some(QuantRecommendation {
            label: q.label.clone(),
            total_bytes: q.total_bytes,
            perf_estimate: est,
            reason: format!(
                "fits with partial CPU offload ({:.1}GB model)",
                q.total_bytes as f64 / 1_073_741_824.0
            ),
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[test]
    fn test_normalize_repo() {
        assert_eq!(normalize_repo("Qwen3-8B"), "unsloth/Qwen3-8B-GGUF");
        assert_eq!(
            normalize_repo("unsloth/Qwen3-8B-GGUF"),
            "unsloth/Qwen3-8B-GGUF"
        );
        assert_eq!(
            normalize_repo("bartowski/Qwen3-8B"),
            "bartowski/Qwen3-8B-GGUF"
        );
    }

    #[test]
    fn test_extract_quant_label() {
        assert_eq!(extract_quant_label("Model-Q4_K_M.gguf"), "Q4_K_M");
        assert_eq!(extract_quant_label("Model-UD-Q4_K_XL.gguf"), "UD-Q4_K_XL");
        assert_eq!(extract_quant_label("Model-BF16.gguf"), "BF16");
        assert_eq!(
            extract_quant_label("Model-Q8_0-00001-of-00003.gguf"),
            "Q8_0"
        );
        assert_eq!(extract_quant_label("Model-IQ4_XS.gguf"), "IQ4_XS");
    }

    #[test]
    fn test_extract_quants() {
        let files = vec![
            HfFileEntry {
                file_type: "file".into(),
                path: "Model-Q4_K_M.gguf".into(),
                size: 5_000_000_000,
            },
            HfFileEntry {
                file_type: "file".into(),
                path: "Model-Q8_0-00001-of-00002.gguf".into(),
                size: 8_000_000_000,
            },
            HfFileEntry {
                file_type: "file".into(),
                path: "Model-Q8_0-00002-of-00002.gguf".into(),
                size: 8_000_000_000,
            },
            HfFileEntry {
                file_type: "file".into(),
                path: "mmproj-BF16.gguf".into(),
                size: 500_000_000,
            },
            HfFileEntry {
                file_type: "file".into(),
                path: "README.md".into(),
                size: 1000,
            },
        ];

        let quants = extract_quants(&files);
        assert_eq!(quants.len(), 2);

        // Q8_0 should be first (higher preference)
        assert_eq!(quants[0].label, "Q8_0");
        assert_eq!(quants[0].total_bytes, 16_000_000_000);
        assert_eq!(quants[0].files.len(), 2);

        assert_eq!(quants[1].label, "Q4_K_M");
        assert_eq!(quants[1].total_bytes, 5_000_000_000);
    }

    #[test]
    fn test_cache_path() {
        let path = cache_path("unsloth/Qwen3-8B-GGUF", "Qwen3-8B-Q4_K_M.gguf").unwrap();
        assert!(
            path.to_str()
                .unwrap()
                .ends_with("unsloth_Qwen3-8B-GGUF_Qwen3-8B-Q4_K_M.gguf")
        );
    }

    #[test]
    fn test_cache_path_rejects_traversal() {
        let repo = "unsloth/Qwen3-8B-GGUF";
        for filename in [
            "../escape.gguf",
            "nested/../../escape.gguf",
            "/etc/passwd",
            "..",
            "",
        ] {
            assert!(
                cache_path(repo, filename).is_err(),
                "{filename:?} should not resolve inside the cache"
            );
        }
    }

    #[test]
    fn test_cache_path_accepts_nested_files() {
        let path = cache_path("unsloth/Qwen3-8B-GGUF", "MTP/mtp-Q8_0.gguf").unwrap();
        assert!(path.starts_with(llama_cache_dir()));
        assert!(
            path.to_str()
                .unwrap()
                .ends_with("unsloth_Qwen3-8B-GGUF_MTP/mtp-Q8_0.gguf"),
            "nested path changed shape: {}",
            path.display()
        );
    }

    #[test]
    fn test_recommend_quant_picks_highest_quality_that_fits() {
        use crate::hardware::{CpuProfile, GpuProfile, HardwareProfile};

        let profile = HardwareProfile {
            gpu: Some(GpuProfile {
                name: "RTX 4090".into(),
                vram_total_mb: 24576,
                compute_capability: (8, 9),
                memory_bandwidth_gbps: 1008.0,
            }),
            cpu: CpuProfile {
                name: "test".into(),
                cores: 8,
                threads: 16,
                ram_total_mb: 65536,
            },
        };

        // Create quants ordered by preference (higher quality first, larger)
        let quants = vec![
            QuantInfo {
                label: "Q8_0".into(),
                files: vec![],
                total_bytes: 10 * 1024 * 1024 * 1024, // 10 GB — too big
                is_downloaded: false,
                perf_estimate: None,
            },
            QuantInfo {
                label: "Q6_K".into(),
                files: vec![],
                total_bytes: 7 * 1024 * 1024 * 1024, // 7 GB — fits
                is_downloaded: false,
                perf_estimate: None,
            },
            QuantInfo {
                label: "Q4_K_M".into(),
                files: vec![],
                total_bytes: 5 * 1024 * 1024 * 1024, // 5 GB — fits
                is_downloaded: false,
                perf_estimate: None,
            },
        ];

        // 8192 MB VRAM free: Q8_0 needs ~10*1.15=11.5 GB (~11776 MB) — doesn't fit
        // Q6_K needs ~7*1.15=8.05 GB (~8243 MB) — fits in 8192 MB
        let rec = recommend_quant(&quants, &profile, 8500, 32000).unwrap();
        assert_eq!(rec.label, "Q6_K");
    }

    #[test]
    fn test_recommend_quant_returns_none_when_nothing_fits() {
        use crate::hardware::{CpuProfile, GpuProfile, HardwareProfile};

        let profile = HardwareProfile {
            gpu: Some(GpuProfile {
                name: "RTX 3060".into(),
                vram_total_mb: 12288,
                compute_capability: (8, 6),
                memory_bandwidth_gbps: 360.0,
            }),
            cpu: CpuProfile {
                name: "test".into(),
                cores: 4,
                threads: 8,
                ram_total_mb: 8192,
            },
        };

        let quants = vec![QuantInfo {
            label: "Q4_K_M".into(),
            files: vec![],
            total_bytes: 30 * 1024 * 1024 * 1024, // 30 GB — way too big
            is_downloaded: false,
            perf_estimate: None,
        }];

        // Only 2 GB VRAM + 4 GB RAM = 6 GB total, model needs ~34.5 GB
        let rec = recommend_quant(&quants, &profile, 2048, 4096);
        assert!(rec.is_none());
    }

    #[test]
    fn test_quant_preference_ordering_ud_variants_first() {
        // Verify UD variants appear before their non-UD counterparts
        let ud_idx = QUANT_PREFERENCE
            .iter()
            .position(|&p| p == "UD-Q4_K_XL")
            .unwrap();
        let q8_idx = QUANT_PREFERENCE.iter().position(|&p| p == "Q8_0").unwrap();
        let q4_km_idx = QUANT_PREFERENCE
            .iter()
            .position(|&p| p == "Q4_K_M")
            .unwrap();
        let f16_idx = QUANT_PREFERENCE.iter().position(|&p| p == "F16").unwrap();

        assert!(ud_idx < q8_idx, "UD variants should come before Q8_0");
        assert!(q8_idx < q4_km_idx, "Q8_0 should come before Q4_K_M");
        assert!(q4_km_idx < f16_idx, "Q4_K_M should come before F16");
    }

    #[test]
    fn test_scan_cache_with_empty_directory() {
        // scan_cache() reads from ~/.cache/llama.cpp which may or may not exist
        // This test verifies it doesn't panic and returns a Vec
        let models = scan_cache(&[]);
        // Just verify it returns without panic — content depends on local cache
        let _ = models.len();
    }

    #[test]
    fn test_normalize_repo_already_normalized() {
        // Already has owner/ prefix and -GGUF suffix
        assert_eq!(
            normalize_repo("bartowski/Llama-3-8B-GGUF"),
            "bartowski/Llama-3-8B-GGUF"
        );
    }

    #[test]
    fn test_normalize_repo_bare_name() {
        // Bare model name with no slash and no -GGUF
        assert_eq!(normalize_repo("Qwen3-8B"), "unsloth/Qwen3-8B-GGUF");
    }

    #[test]
    fn test_normalize_repo_with_owner_no_gguf() {
        // Has owner/ but no -GGUF suffix
        assert_eq!(
            normalize_repo("bartowski/Qwen3-8B"),
            "bartowski/Qwen3-8B-GGUF"
        );
    }

    #[test]
    fn test_normalize_repo_case_insensitive_gguf_suffix() {
        // The function uses to_uppercase().ends_with("-GGUF"), so lowercase
        // "-gguf" is also recognized as having the GGUF suffix
        assert_eq!(normalize_repo("test/model-gguf"), "test/model-gguf");
        assert_eq!(normalize_repo("test/model-GGUF"), "test/model-GGUF");
        assert_eq!(normalize_repo("test/model-Gguf"), "test/model-Gguf");
    }

    // --- LAN-1092 ---

    fn quant(label: &str) -> QuantInfo {
        QuantInfo {
            label: label.into(),
            files: vec![],
            total_bytes: 0,
            is_downloaded: false,
            perf_estimate: None,
        }
    }

    fn cached(repo: &str, label: &str) -> CachedModel {
        cached_with_size(repo, label, 0)
    }

    fn cached_with_size(repo: &str, label: &str, size_bytes: u64) -> CachedModel {
        CachedModel {
            repo: repo.into(),
            quant_label: label.into(),
            path: PathBuf::from("/dev/null"),
            size_bytes,
        }
    }

    #[test]
    fn test_mark_downloaded_does_not_leak_across_repos() {
        // UD-Q6_K_XL cached for Qwen3.8 must not mark a *different* repo's
        // UD-Q6_K_XL as already downloaded — that skips a multi-GB download.
        let mut quants = vec![quant("UD-Q6_K_XL"), quant("Q4_K_M")];
        let cache = vec![cached("unsloth/Qwen3.8-27B-GGUF", "UD-Q6_K_XL")];

        mark_downloaded_from(&mut quants, &cache, Some("unsloth/Gemma-4-31B-GGUF"));
        assert!(!quants[0].is_downloaded, "other repo's quant leaked in");
        assert!(!quants[1].is_downloaded);

        mark_downloaded_from(&mut quants, &cache, Some("unsloth/Qwen3.8-27B-GGUF"));
        assert!(quants[0].is_downloaded, "own repo's quant must still match");
        assert!(!quants[1].is_downloaded);
    }

    #[test]
    fn test_mark_downloaded_requires_every_shard() {
        let repo = "unsloth/Sharded-GGUF";
        let mut quants = vec![QuantInfo {
            label: "Q8_0".into(),
            files: vec![
                QuantFile {
                    path: "Model-Q8_0-00001-of-00002.gguf".into(),
                    size: 400,
                },
                QuantFile {
                    path: "Model-Q8_0-00002-of-00002.gguf".into(),
                    size: 600,
                },
            ],
            total_bytes: 1000,
            is_downloaded: false,
            perf_estimate: None,
        }];

        // One of two shards: not downloaded.
        mark_downloaded_from(
            &mut quants,
            &[cached_with_size(repo, "Q8_0", 400)],
            Some(repo),
        );
        assert!(
            !quants[0].is_downloaded,
            "one shard marked a two-shard quant complete"
        );

        // Both shards with the expected sizes: downloaded.
        mark_downloaded_from(
            &mut quants,
            &[
                cached_with_size(repo, "Q8_0", 400),
                cached_with_size(repo, "Q8_0", 600),
            ],
            Some(repo),
        );
        assert!(
            quants[0].is_downloaded,
            "complete shard set was not marked downloaded"
        );

        // Right file count but short total (a shard truncated on disk).
        mark_downloaded_from(
            &mut quants,
            &[
                cached_with_size(repo, "Q8_0", 400),
                cached_with_size(repo, "Q8_0", 599),
            ],
            Some(repo),
        );
        assert!(
            !quants[0].is_downloaded,
            "short shards marked the quant complete"
        );

        // Same labels and sizes in another repo must not count.
        mark_downloaded_from(
            &mut quants,
            &[
                cached_with_size("unsloth/Other-GGUF", "Q8_0", 400),
                cached_with_size("unsloth/Other-GGUF", "Q8_0", 600),
            ],
            Some(repo),
        );
        assert!(
            !quants[0].is_downloaded,
            "another repo's shards marked this quant complete"
        );
    }

    #[test]
    fn test_sweep_partials_removes_only_part_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let nested = root.join("MTP");
        std::fs::create_dir_all(&nested).unwrap();

        // i32::MAX is above any kernel pid_max, so that owner is never alive.
        let dead = i32::MAX;
        std::fs::write(root.join(format!("a.gguf.{dead}.456.0.part")), b"x").unwrap();
        std::fs::write(root.join("keep.gguf"), b"y").unwrap();
        std::fs::write(nested.join(format!("b.gguf.{dead}.2.3.part")), b"z").unwrap();
        std::fs::write(nested.join("keep2.gguf"), b"w").unwrap();

        assert_eq!(sweep_partials_in(root), 2);
        assert!(!root.join(format!("a.gguf.{dead}.456.0.part")).exists());
        assert!(!nested.join(format!("b.gguf.{dead}.2.3.part")).exists());
        assert!(root.join("keep.gguf").exists(), "swept a real model file");
        assert!(
            nested.join("keep2.gguf").exists(),
            "swept a real nested model file"
        );
    }

    #[test]
    fn test_sweep_partials_keeps_live_owner_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let live = root.join(format!("a.gguf.{}.1.0.part", std::process::id()));
        let dead = root.join(format!("b.gguf.{}.1.0.part", i32::MAX));
        std::fs::write(&live, b"x").unwrap();
        std::fs::write(&dead, b"y").unwrap();

        // A symlinked directory outside the cache must not be walked.
        let outside = tempfile::tempdir().unwrap();
        let outside_part = outside.path().join(format!("c.gguf.{}.1.0.part", i32::MAX));
        std::fs::write(&outside_part, b"z").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();

        assert_eq!(sweep_partials_in(root), 1);
        assert!(live.exists(), "swept a live process's in-progress download");
        assert!(!dead.exists(), "kept a dead process's partial");
        assert!(outside_part.exists(), "followed a symlink out of the cache");
    }

    #[test]
    fn test_mark_downloaded_accepts_collapsed_hub_shards() {
        // scan_hf_hub_dir reports a sharded quant as ONE entry with the summed
        // size; that must still count as complete.
        let repo = "unsloth/Sharded-GGUF";
        let shard = |path: &str, size| QuantFile {
            path: path.into(),
            size,
        };
        let mut quants = vec![QuantInfo {
            label: "Q8_0".into(),
            files: vec![
                shard("Model-Q8_0-00001-of-00002.gguf", 400),
                shard("Model-Q8_0-00002-of-00002.gguf", 600),
            ],
            total_bytes: 1000,
            is_downloaded: false,
            perf_estimate: None,
        }];

        mark_downloaded_from(
            &mut quants,
            &[cached_with_size(repo, "Q8_0", 1000)],
            Some(repo),
        );
        assert!(quants[0].is_downloaded, "complete hub quant not marked");

        // Only one shard in the hub snapshot: the collapsed size is short.
        mark_downloaded_from(
            &mut quants,
            &[cached_with_size(repo, "Q8_0", 400)],
            Some(repo),
        );
        assert!(
            !quants[0].is_downloaded,
            "partial hub quant marked complete"
        );
    }

    #[test]
    fn test_verify_download_size_rejects_mismatch() {
        assert!(verify_download_size(Some(10), Some(10), 10).is_ok());
        assert!(verify_download_size(None, None, 0).is_ok());
        assert!(
            verify_download_size(Some(10), None, 9).is_err(),
            "listing size mismatch accepted"
        );
        assert!(
            verify_download_size(None, Some(10), 11).is_err(),
            "content-length mismatch accepted"
        );
    }

    /// Build `hub/models--{owner}--{name}/` with the given snapshots.
    /// Each snapshot is `(revision, files)` where a file path may contain `/`.
    fn write_hub_repo(hub: &Path, dir_name: &str, snapshots: &[(&str, &[(&str, u64)])]) {
        for (rev, files) in snapshots {
            let snap = hub.join(dir_name).join("snapshots").join(rev);
            for (rel, size) in *files {
                let path = snap.join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, vec![0u8; *size as usize]).unwrap();
            }
            // Snapshots land oldest-first, so readdir order and mtime order
            // both put the last-written one last.
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn write_ref_main(hub: &Path, dir_name: &str, rev: &str) {
        let refs = hub.join(dir_name).join("refs");
        std::fs::create_dir_all(&refs).unwrap();
        std::fs::write(refs.join("main"), format!("{rev}\n")).unwrap();
    }

    #[test]
    fn test_hub_scan_follows_refs_main_not_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let hub = tmp.path();
        let dir = "models--unsloth--Qwen3.6-27B-GGUF";

        // "current" is written FIRST, so it is both older and earlier in
        // readdir than the stale snapshot. Only refs/main can pick it.
        write_hub_repo(
            hub,
            dir,
            &[
                ("aaaacurrent", &[("Model-UD-Q6_K_XL.gguf", 100)]),
                ("zzzzstale", &[("Model-UD-Q6_K_XL.gguf", 200)]),
            ],
        );
        write_ref_main(hub, dir, "aaaacurrent");

        let mut models = Vec::new();
        scan_hf_hub_dir(hub, &mut models);

        assert_eq!(models.len(), 1, "one snapshot only, got {models:?}");
        assert_eq!(models[0].size_bytes, 100, "picked the stale snapshot");
        assert!(models[0].path.to_str().unwrap().contains("aaaacurrent"));
    }

    #[test]
    fn test_hub_scan_falls_back_to_newest_when_no_refs_main() {
        let tmp = tempfile::tempdir().unwrap();
        let hub = tmp.path();
        let dir = "models--unsloth--Pinned-GGUF";

        // A revision-pinned download never writes refs/main; newest wins.
        write_hub_repo(
            hub,
            dir,
            &[
                ("zzzzold", &[("Model-Q4_K_M.gguf", 100)]),
                ("aaaanew", &[("Model-Q4_K_M.gguf", 200)]),
            ],
        );

        let mut models = Vec::new();
        scan_hf_hub_dir(hub, &mut models);

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].size_bytes, 200, "picked the older snapshot");
    }

    #[test]
    fn test_hub_scan_sums_shards_like_extract_quants() {
        let tmp = tempfile::tempdir().unwrap();
        let hub = tmp.path();

        write_hub_repo(
            hub,
            "models--unsloth--Sharded-GGUF",
            &[(
                "rev1",
                &[
                    ("Model-Q8_0-00001-of-00002.gguf", 300),
                    ("Model-Q8_0-00002-of-00002.gguf", 700),
                ],
            )],
        );

        let mut models = Vec::new();
        scan_hf_hub_dir(hub, &mut models);

        assert_eq!(models.len(), 1, "shards must collapse to one quant");
        assert_eq!(models[0].quant_label, "Q8_0");
        assert_eq!(models[0].size_bytes, 1000, "only one shard was counted");
        assert!(
            models[0].path.to_str().unwrap().contains("00001-of-00002"),
            "should point at the first shard, got {:?}",
            models[0].path
        );
    }

    #[test]
    fn test_hub_scan_finds_subdirectory_quants() {
        let tmp = tempfile::tempdir().unwrap();
        let hub = tmp.path();

        // Unsloth ships MTP heads nested one level down.
        write_hub_repo(
            hub,
            "models--unsloth--Nested-GGUF",
            &[(
                "rev1",
                &[
                    ("Model-UD-Q6_K_XL.gguf", 100),
                    ("MTP/mtp-Q8_0.gguf", 50),
                    ("mmproj-BF16.gguf", 10),
                ],
            )],
        );

        let mut models = Vec::new();
        scan_hf_hub_dir(hub, &mut models);

        let labels: Vec<&str> = models.iter().map(|m| m.quant_label.as_str()).collect();
        assert!(
            labels.contains(&"Q8_0"),
            "missed MTP/ subdir, got {labels:?}"
        );
        assert!(labels.contains(&"UD-Q6_K_XL"));
        assert!(!labels.contains(&"BF16"), "mmproj must stay excluded");
    }

    #[test]
    fn test_recommend_quant_partial_offload_fallback() {
        use crate::hardware::{CpuProfile, FitMode, GpuProfile, HardwareProfile};

        let profile = HardwareProfile {
            gpu: Some(GpuProfile {
                name: "RTX 4090".into(),
                vram_total_mb: 24576,
                compute_capability: (8, 9),
                memory_bandwidth_gbps: 1008.0,
            }),
            cpu: CpuProfile {
                name: "test".into(),
                cores: 8,
                threads: 16,
                ram_total_mb: 65536,
            },
        };

        let quants = vec![QuantInfo {
            label: "Q4_K_M".into(),
            files: vec![],
            total_bytes: 20 * 1024 * 1024 * 1024, // 20 GB
            is_downloaded: false,
            perf_estimate: None,
        }];

        // VRAM = 10 GB (too small for full GPU: 20*1.15=23 GB)
        // but VRAM + RAM = 10 + 20 = 30 GB > 23 GB → partial offload
        let rec = recommend_quant(&quants, &profile, 10240, 20480).unwrap();
        assert_eq!(rec.label, "Q4_K_M");
        assert_eq!(rec.perf_estimate.fit_mode, FitMode::PartialOffload);
    }

    // ponytail: see the twin in releases.rs for the mechanism and its ceiling.
    // Both clients matter: an unbounded connect on either stalls a model pull
    // for the full kernel SYN timeout.
    #[tokio::test]
    async fn test_hf_client_bounds_connect_to_blackhole() {
        let hf = HfClient::new();
        for (name, client) in [("api", &hf.client), ("download", &hf.download_client)] {
            let started = std::time::Instant::now();
            let _ = client.get("http://192.0.2.1:81/").send().await;
            let elapsed = started.elapsed();
            assert!(
                elapsed < std::time::Duration::from_secs(10),
                "{name} client: connect to a blackholed peer took {elapsed:?}; connect_timeout is not applied"
            );
        }
    }

    /// Serve one HTTP response whose body trickles out over `secs`, then exit.
    /// Returns the bound URL and the exact body that will be sent.
    async fn spawn_trickle_server(secs: u64) -> (String, Vec<u8>) {
        const CHUNKS_PER_SEC: u64 = 4;
        let chunks = secs * CHUNKS_PER_SEC;
        let body: Vec<u8> = (0..chunks)
            .flat_map(|i| format!("chunk{i:06}\n").into_bytes())
            .collect();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/model.gguf", listener.local_addr().unwrap());
        let served = body.clone();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Drain the request line/headers so the client's write completes.
            let mut scratch = [0u8; 4096];
            let _ = sock.read(&mut scratch).await;

            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                served.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            let gap = std::time::Duration::from_millis(1000 / CHUNKS_PER_SEC);
            for chunk in served.chunks(12) {
                if sock.write_all(chunk).await.is_err() {
                    return;
                }
                let _ = sock.flush().await;
                tokio::time::sleep(gap).await;
            }
        });
        (url, body)
    }

    /// Serve one fixed body with a matching Content-Length, then close.
    async fn spawn_fixed_body_server(body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/model.gguf", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut scratch = [0u8; 4096];
            let _ = sock.read(&mut scratch).await;

            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(&body).await.unwrap();
            let _ = sock.flush().await;
        });
        url
    }

    // A body that is complete over the wire but shorter than the listing's
    // size must never be renamed into place, and must not leave a `.part`.
    #[tokio::test]
    async fn test_download_size_mismatch_cleans_up_partial() {
        let body = vec![7u8; 64];
        let url = spawn_fixed_body_server(body).await;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("model.gguf");

        let err = HfClient::new()
            .download_url(&url, "repo", "model.gguf", &dest, Some(128), None)
            .await
            .unwrap_err();
        assert!(err.contains("size mismatch"), "unexpected error: {err}");
        assert!(!dest.exists(), "wrong-size body became the final file");

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "failed download left temp files: {leftovers:?}"
        );
    }

    // LAN-1146: reqwest's `.timeout()` is a total deadline covering the streamed
    // body, so the old shared 30s client aborted every download longer than 30s —
    // i.e. every real GGUF. This drives the production download client against a
    // slow-but-healthy body and asserts it completes.
    //
    // Default trickle is 3s to keep CI cheap: at that length it proves the whole
    // streaming path (progress, .part, rename) works, but NOT the 30s cliff.
    // Set ROOKERY_TEST_TRICKLE_SECS=35 to prove the cliff — that run fails at
    // ~30.0s with "download stream error" if the total timeout comes back.
    #[tokio::test]
    async fn test_download_survives_body_longer_than_api_timeout() {
        let secs: u64 = std::env::var("ROOKERY_TEST_TRICKLE_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3);
        let (url, body) = spawn_trickle_server(secs).await;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("model.gguf");
        let (tx, rx) = tokio::sync::watch::channel(DownloadProgress {
            repo: String::new(),
            file: String::new(),
            bytes_downloaded: 0,
            bytes_total: 0,
            done: false,
        });

        let started = std::time::Instant::now();
        HfClient::new()
            .download_url(
                &url,
                "repo",
                "model.gguf",
                &dest,
                Some(body.len() as u64),
                Some(&tx),
            )
            .await
            .unwrap_or_else(|e| panic!("download failed after {:?}: {e}", started.elapsed()));

        assert!(
            started.elapsed() >= std::time::Duration::from_secs(secs - 1),
            "server did not actually trickle; test proves nothing"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert!(
            !dir.path().join("model.gguf.part").exists(),
            ".part was not renamed away"
        );
        let progress = rx.borrow();
        assert!(progress.done);
        assert_eq!(progress.bytes_downloaded, body.len() as u64);
    }
}
