use crate::validation::{is_safe_repo_path, is_valid_repo_slug, percent_encode_path};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Maximum size of a fetched source file (2 MiB). Prevents multi-hundred-megabyte
/// generated or binary blobs from exhausting memory or bloating SQLite `source_cache`.
const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;

/// Fetch a file's content from GitHub using raw.githubusercontent.com.
///
/// This is faster than the Contents API — no JSON encoding/decoding overhead.
/// URL format: `https://raw.githubusercontent.com/{owner}/{repo}/{ref}/{path}`
///
/// Falls back to HEAD of the default branch if no commit SHA is provided.
pub async fn fetch_source(
    github_repo: &str,
    file_path: &str,
    commit_sha: Option<&str>,
    github_token: Option<&str>,
) -> Option<String> {
    // Both values land in the URL path, and both originate from data the
    // dashboard accepted over the network (project settings and coverage
    // reports). Validate before building the request.
    if !is_valid_repo_slug(github_repo) || !is_safe_repo_path(file_path) {
        tracing::warn!(repo = %github_repo, path = %file_path, "Rejected unsafe source fetch");
        return None;
    }
    if commit_sha.is_some_and(|sha| !is_valid_git_ref(sha)) {
        return None;
    }

    let client = crate::http_client();
    let git_ref = commit_sha.unwrap_or("HEAD");
    let encoded_path = percent_encode_path(file_path);
    let url = format!(
        "https://raw.githubusercontent.com/{}/{}/{}",
        github_repo, git_ref, encoded_path
    );

    let mut req = client.get(&url).header("User-Agent", "omnivore-dashboard");

    if let Some(token) = github_token {
        req = req.header("Authorization", format!("Bearer {}", token));
    }

    let mut resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_SOURCE_BYTES as u64)
    {
        tracing::warn!(repo = %github_repo, path = %file_path, "Skipped oversized source file");
        return None;
    }

    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if buf.len().saturating_add(chunk.len()) > MAX_SOURCE_BYTES {
            tracing::warn!(repo = %github_repo, path = %file_path, "Aborted oversized source file download");
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).ok()
}

/// A git ref safe to interpolate into a URL path: a commit SHA, tag, or branch
/// name without traversal or separators of its own.
fn is_valid_git_ref(git_ref: &str) -> bool {
    !git_ref.is_empty()
        && git_ref.len() <= 100
        && git_ref != "."
        && git_ref != ".."
        && git_ref
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

// -- Repo tree cache for file path resolution --

#[derive(Deserialize)]
struct TreeResponse {
    tree: Vec<TreeEntry>,
}

#[derive(Deserialize)]
struct TreeEntry {
    path: String,
    #[serde(rename = "type")]
    entry_type: String,
}

type TreeIndex = HashMap<String, Vec<String>>;

/// In-memory cache: repo → (fetched_at, Arc<{ filename → full_paths }>).
///
/// Entries expire after `TREE_TTL`, the map is capped at `TREE_CACHE_MAX_REPOS`,
/// and the index is wrapped in an `Arc` so cache hits clone a reference count
/// instead of deep-copying tens of thousands of file path strings.
static TREE_CACHE: std::sync::LazyLock<Mutex<HashMap<String, CachedTree>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

struct CachedTree {
    fetched_at: std::time::Instant,
    index: Arc<TreeIndex>,
}

/// How long a repo's file listing stays usable.
///
/// The tree is only used to map a coverage path onto a repo path, so staleness
/// costs a re-resolve, not correctness. Fifteen minutes keeps a browsing
/// session to one API call while still picking up renames.
const TREE_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Cap on distinct repos held in memory. A dashboard with many linked projects
/// would otherwise accumulate every one of their file listings.
const TREE_CACHE_MAX_REPOS: usize = 32;

/// Resolve a coverage file path against a prebuilt `filename -> [full_paths]` tree index.
pub fn resolve_file_path_in_tree(
    tree: &TreeIndex,
    coverage_path: &str,
    source_root: Option<&str>,
) -> Option<String> {
    let norm_cov = coverage_path.trim().replace('\\', "/");
    let norm_cov = norm_cov.trim_matches('/');
    if norm_cov.is_empty() {
        return None;
    }

    let filename = norm_cov.rsplit('/').next()?;
    let paths = tree.get(filename)?;

    let root_prefix = source_root
        .map(|s| s.trim().replace('\\', "/"))
        .map(|s| s.trim_matches('/').to_string())
        .filter(|s| !s.is_empty());
    let root_slash = root_prefix.as_deref().map(|p| format!("{p}/"));

    let in_root = |p: &str| -> bool {
        match (root_prefix.as_deref(), root_slash.as_deref()) {
            (Some(prefix), Some(slash)) => p == prefix || p.starts_with(slash),
            _ => true,
        }
    };

    // Exact or path-boundary suffix match within the filename bucket (O(k) where k is
    // the tiny number of files sharing that filename, instead of scanning the entire repo).
    let suffix = format!("/{norm_cov}");
    let mut matches: Vec<&String> = paths
        .iter()
        .filter(|full_path| full_path.as_str() == norm_cov || full_path.ends_with(&suffix))
        .collect();

    if root_prefix.is_some() {
        let scoped: Vec<&String> = matches.iter().copied().filter(|p| in_root(p)).collect();
        if !scoped.is_empty() {
            matches = scoped;
        }
    }

    if matches.len() == 1 {
        return Some(matches[0].clone());
    }

    // Multiple matches — prefer src/main paths (Java/Kotlin convention)
    if matches.len() > 1 {
        let src_main: Vec<&&String> = matches
            .iter()
            .filter(|p| p.contains("/src/main/"))
            .collect();
        if src_main.len() == 1 {
            return Some((**src_main[0]).clone());
        }
        // If still ambiguous, return the shortest path (deterministic tie-break)
        matches.sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        return Some(matches[0].clone());
    }

    // No suffix match — fall back to best overlapping path within the filename bucket
    let candidates: Vec<&String> = if root_prefix.is_some() {
        let scoped: Vec<&String> = paths.iter().filter(|p| in_root(p)).collect();
        if scoped.is_empty() {
            paths.iter().collect()
        } else {
            scoped
        }
    } else {
        paths.iter().collect()
    };

    if candidates.len() == 1 {
        return Some(candidates[0].clone());
    }

    let parts: Vec<&str> = norm_cov.split('/').collect();
    let mut best: Option<(&String, usize)> = None;
    for path in candidates {
        let overlap = parts
            .iter()
            .rev()
            .zip(path.rsplit('/'))
            .take_while(|(a, b)| *a == b)
            .count();
        let better = match best {
            None => true,
            Some((best_path, best_overlap)) => {
                overlap > best_overlap
                    || (overlap == best_overlap && path.as_str() < best_path.as_str())
            }
        };
        if better {
            best = Some((path, overlap));
        }
    }
    best.map(|(p, _)| p.clone())
}

/// Fetch the repo's file tree (single API call, cached) and find the best match
/// for a coverage file path like `com/example/Foo.kt`.
///
/// When `source_root` is provided (e.g., `app/src/main/kotlin` in a monorepo),
/// candidates under that subdirectory are preferred before falling back to the
/// full tree.
pub async fn resolve_file_path(
    github_repo: &str,
    coverage_path: &str,
    source_root: Option<&str>,
    github_token: Option<&str>,
) -> Option<String> {
    let tree = get_or_fetch_tree(github_repo, github_token).await?;
    resolve_file_path_in_tree(&tree, coverage_path, source_root)
}

/// Cap recursive Git Trees API responses at 16 MiB so an unexpectedly huge
/// repository tree cannot OOM the dashboard process.
const MAX_TREE_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Per-repo async lock map used to coalesce concurrent cold-cache Git Trees
/// API fetches (singleflight) so parallel file views don't stampede GitHub.
static TREE_INFLIGHT: std::sync::LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn lookup_cached_tree(github_repo: &str) -> Option<Arc<TreeIndex>> {
    let mut cache = TREE_CACHE.lock().ok()?;
    // Drop anything past its TTL while we hold the lock — cheap, and it
    // keeps the map from growing with repos nobody looks at any more.
    cache.retain(|_, entry| entry.fetched_at.elapsed() < TREE_TTL);
    cache.get(github_repo).map(|entry| Arc::clone(&entry.index))
}

async fn read_response_capped(mut resp: reqwest::Response, max_bytes: usize) -> Option<Vec<u8>> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return None;
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    Some(buf)
}

async fn get_or_fetch_tree(
    github_repo: &str,
    github_token: Option<&str>,
) -> Option<Arc<TreeIndex>> {
    if !is_valid_repo_slug(github_repo) {
        tracing::warn!(repo = %github_repo, "Rejected tree fetch for invalid repo slug");
        return None;
    }

    // Fast path: cache hit without acquiring per-repo inflight lock.
    if let Some(hit) = lookup_cached_tree(github_repo) {
        return Some(hit);
    }

    // Acquire per-repo singleflight lock so concurrent cold requests wait
    // instead of firing duplicate GitHub API calls.
    let repo_lock = {
        let mut inflight = TREE_INFLIGHT.lock().ok()?;
        inflight.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(
            inflight
                .entry(github_repo.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    };
    let _guard = repo_lock.lock().await;

    // Re-check cache after acquiring singleflight lock — an earlier caller may
    // have just populated it.
    if let Some(hit) = lookup_cached_tree(github_repo) {
        return Some(hit);
    }

    // Fetch from GitHub Git Trees API (recursive, single call)
    let client = crate::http_client();
    let url = format!(
        "https://api.github.com/repos/{}/git/trees/HEAD?recursive=1",
        github_repo
    );

    let mut req = client
        .get(&url)
        .header("User-Agent", "omnivore-dashboard")
        .header("Accept", "application/vnd.github+json");

    if let Some(token) = github_token {
        req = req.header("Authorization", format!("Bearer {}", token));
    }

    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        tracing::warn!(repo = %github_repo, status = %resp.status(), "Failed to fetch repo tree");
        return None;
    }

    let bytes = match read_response_capped(resp, MAX_TREE_RESPONSE_BYTES).await {
        Some(b) => b,
        None => {
            tracing::warn!(
                repo = %github_repo,
                limit = MAX_TREE_RESPONSE_BYTES,
                "Skipped repo tree response exceeding byte ceiling"
            );
            return None;
        }
    };
    let tree_resp: TreeResponse = serde_json::from_slice(&bytes).ok()?;

    // Build filename → [full_paths] index (only blobs, not directories)
    let mut index: TreeIndex = HashMap::new();
    for entry in &tree_resp.tree {
        if entry.entry_type == "blob" {
            let filename = entry.path.rsplit('/').next().unwrap_or(&entry.path);
            index
                .entry(filename.to_string())
                .or_default()
                .push(entry.path.clone());
        }
    }

    tracing::info!(repo = %github_repo, files = index.values().map(|v| v.len()).sum::<usize>(), "Cached repo file tree");
    let shared = Arc::new(index);

    // Cache it
    {
        if let Ok(mut cache) = TREE_CACHE.lock() {
            if cache.len() >= TREE_CACHE_MAX_REPOS {
                // Evict the oldest rather than clearing everything, so one new
                // repo doesn't cost every active session its cache.
                if let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, e)| e.fetched_at)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest);
                }
            }
            cache.insert(
                github_repo.to_string(),
                CachedTree {
                    fetched_at: std::time::Instant::now(),
                    index: Arc::clone(&shared),
                },
            );
        }
    }

    Some(shared)
}

/// Clear the cached tree for a repo (e.g., after a new ingest with a different commit).
pub fn invalidate_tree_cache(github_repo: &str) {
    if let Ok(mut cache) = TREE_CACHE.lock() {
        cache.remove(github_repo);
    }
}
