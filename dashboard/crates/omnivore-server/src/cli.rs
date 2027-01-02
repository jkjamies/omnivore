//! CLI argument parsing and subcommands (`serve`, `upload`, `healthcheck`).
//!
//! Keeps `omnivore-dashboard` as a single self-contained binary with zero extra
//! CLI crate dependencies:
//! - `omnivore-dashboard` / `omnivore-dashboard serve`: run the HTTP server
//! - `omnivore-dashboard upload ...`: upload coverage reports from any CI or local shell
//! - `omnivore-dashboard healthcheck [url]`: probe `/api/v1/health` (used by Docker HEALTHCHECK)

use anyhow::{Context, Result, bail};
use axum::body::Bytes;
use omnivore_core::model::coverage::target as coverage_target;
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncReadExt;

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Serve,
    Upload(Box<UploadArgs>),
    Healthcheck { url: Option<String> },
    Help,
    Version,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct UploadArgs {
    pub server: String,
    pub project_id: String,
    pub project_name: Option<String>,
    pub files: Vec<(PathBuf, Option<String>)>,
    pub format: Option<String>,
    pub api_key: Option<String>,
    pub github_token: Option<String>,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub github_repo: Option<String>,
    pub pr_number: Option<u64>,
    pub base_branch: Option<String>,
    pub fail_on_gate: bool,
}

pub const HELP_TEXT: &str = "\
Omnivore — Self-hosted polyglot code coverage dashboard & CLI

USAGE:
  omnivore-dashboard [serve]
  omnivore-dashboard upload [OPTIONS]
  omnivore-dashboard healthcheck [URL]

SUBCOMMANDS:
  serve         Start the HTTP dashboard & MCP server (default when omitted)
  upload        Upload one or more coverage reports to an Omnivore server
  healthcheck   Check /api/v1/health and exit 0 on HTTP 200 (for container probes)

UPLOAD OPTIONS:
  --server <URL>           Omnivore server URL (or OMNIVORE_SERVER / OMNIVORE_DASHBOARD_URL)
  --project <ID>           Project identifier (required)
  --project-name <NAME>    Display name (defaults to project ID)
  --file <PATH[:TARGET]>   Coverage file to upload, optional :TARGET suffix (repeatable)
  --format <FMT>           kover|jacoco|cobertura|lcov|llvm-cov|go|python|omnivore (auto-detected if omitted)
  --api-key <KEY>          Upload API key (or OMNIVORE_API_KEY env var)
  --github-token <TOKEN>   GitHub token for PR comments/diff gates (or OMNIVORE_GITHUB_TOKEN)
  --branch <NAME>          Branch name (auto-detected from common CI env vars if omitted)
  --commit <SHA>           Commit SHA (auto-detected from common CI env vars / PR head SHA if omitted)
  --github-repo <O/R>      GitHub owner/repo slug for PR comments & commit status
  --pr <NUMBER>            Pull request number (auto-detected from CI env vars if omitted)
  --base-branch <NAME>     Base branch for PR delta comparison (auto-detected from CI env vars if omitted)
  --fail-on-gate           Exit with code 1 if the server reports gate_passed: false
";

/// Parse CLI arguments (excluding argv[0]), reading CI defaults from the
/// current process environment.
pub fn parse_args<I, S>(args: I) -> Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    parse_args_with_env(args, env_non_empty)
}

/// Parse CLI arguments (excluding argv[0]) using a caller-supplied environment
/// lookup function for CI default fallback.
pub fn parse_args_with_env<I, S, F>(args: I, get_env: F) -> Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
    F: Fn(&str) -> Option<String>,
{
    let raw: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    if raw.is_empty() {
        return Ok(Command::Serve);
    }

    match raw[0].as_str() {
        "serve" => match raw.get(1).map(String::as_str) {
            None => Ok(Command::Serve),
            Some("-h" | "--help") if raw.len() == 2 => Ok(Command::Help),
            Some(other) => bail!("Unexpected argument '{other}' for 'serve'. Run with --help."),
        },
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" | "version" => Ok(Command::Version),
        "healthcheck" => match raw.get(1).map(String::as_str) {
            None => Ok(Command::Healthcheck { url: None }),
            Some("-h" | "--help") if raw.len() == 2 => Ok(Command::Help),
            Some(url) if raw.len() == 2 && !url.starts_with('-') => Ok(Command::Healthcheck {
                url: Some(url.to_string()),
            }),
            Some(other) => {
                bail!("Unexpected argument '{other}' for 'healthcheck'. Run with --help.")
            }
        },
        "upload" => parse_upload_args(&raw[1..], get_env),
        other => bail!("Unknown subcommand '{other}'. Run with --help for usage."),
    }
}

fn parse_upload_args<F>(args: &[String], get_env: F) -> Result<Command>
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = UploadArgs::default();
    let mut i = 0;

    while i < args.len() {
        let token = args[i].as_str();
        let (flag, inline_val) = match token.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v.to_string())),
            _ => (token, None),
        };

        let next = |idx: &mut usize, inline: Option<String>, name: &str| -> Result<String> {
            if let Some(v) = inline {
                return Ok(v);
            }
            *idx += 1;
            args.get(*idx)
                .cloned()
                .with_context(|| format!("Missing value for {name}"))
        };

        let non_empty = |val: String| -> Option<String> {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };

        match flag {
            "-h" | "--help" => return Ok(Command::Help),
            "--server" | "-s" => out.server = next(&mut i, inline_val, "--server")?,
            "--project" | "--project-id" | "-p" => {
                out.project_id = next(&mut i, inline_val, "--project")?;
            }
            "--project-name" => {
                out.project_name = non_empty(next(&mut i, inline_val, "--project-name")?);
            }
            "--file" | "-f" => {
                let val = next(&mut i, inline_val, "--file")?;
                out.files.push(split_file_and_target(&val));
            }
            "--format" => out.format = non_empty(next(&mut i, inline_val, "--format")?),
            "--api-key" => out.api_key = non_empty(next(&mut i, inline_val, "--api-key")?),
            "--github-token" => {
                out.github_token = non_empty(next(&mut i, inline_val, "--github-token")?);
            }
            "--branch" => out.branch = non_empty(next(&mut i, inline_val, "--branch")?),
            "--commit" | "--commit-sha" => {
                out.commit_sha = non_empty(next(&mut i, inline_val, "--commit")?);
            }
            "--github-repo" => {
                out.github_repo = non_empty(next(&mut i, inline_val, "--github-repo")?);
            }
            "--pr" | "--pr-number" => {
                let v = next(&mut i, inline_val, "--pr")?;
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    out.pr_number = None;
                } else {
                    let parsed = trimmed
                        .parse::<u64>()
                        .with_context(|| format!("Invalid --pr value '{v}'"))?;
                    if parsed == 0 || i64::try_from(parsed).is_err() {
                        bail!("--pr must be a positive integer");
                    }
                    out.pr_number = Some(parsed);
                }
            }
            "--base-branch" => {
                out.base_branch = non_empty(next(&mut i, inline_val, "--base-branch")?);
            }
            "--fail-on-gate" => {
                if inline_val.is_some() {
                    bail!("--fail-on-gate does not accept a value");
                }
                out.fail_on_gate = true;
            }
            other => bail!("Unknown upload flag '{other}'. Run with --help for usage."),
        }
        i += 1;
    }

    out.server = out.server.trim().to_string();
    out.project_id = out.project_id.trim().to_string();

    apply_ci_defaults(&mut out, get_env);

    if out.server.is_empty() {
        bail!("--server (or OMNIVORE_SERVER) is required");
    }
    if out.project_id.is_empty() {
        bail!("--project is required");
    }
    if out.files.is_empty() {
        bail!("At least one --file <PATH[:TARGET]> is required");
    }

    Ok(Command::Upload(Box::new(out)))
}

#[derive(Deserialize)]
struct GitHubEventPayload {
    pull_request: Option<GitHubPullRequest>,
}

#[derive(Deserialize)]
struct GitHubPullRequest {
    number: Option<u64>,
    head: Option<GitHubPrRef>,
    base: Option<GitHubPrRef>,
}

#[derive(Deserialize)]
struct GitHubPrRef {
    sha: Option<String>,
    #[serde(rename = "ref")]
    ref_name: Option<String>,
}

/// Maximum size read from `GITHUB_EVENT_PATH` when extracting PR metadata.
const MAX_GITHUB_EVENT_BYTES: u64 = 2 * 1024 * 1024;

fn parse_github_pr_event(path: &str) -> Option<GitHubPullRequest> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(MAX_GITHUB_EVENT_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_GITHUB_EVENT_BYTES {
        return None;
    }
    serde_json::from_slice::<GitHubEventPayload>(&buf)
        .ok()
        .and_then(|e| e.pull_request)
}

fn parse_positive_pr_number(raw: &str) -> Option<u64> {
    let parsed = raw.trim().parse::<u64>().ok()?;
    if parsed > 0 && i64::try_from(parsed).is_ok() {
        Some(parsed)
    } else {
        None
    }
}

fn non_empty_trimmed(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Populate unset [`UploadArgs`] fields from standard CI environment variables
/// (GitHub Actions, GitLab CI, Buildkite) and GitHub's `GITHUB_EVENT_PATH`.
pub fn apply_ci_defaults<F>(out: &mut UploadArgs, get_env: F)
where
    F: Fn(&str) -> Option<String>,
{
    if out.server.is_empty() {
        out.server = get_env("OMNIVORE_SERVER")
            .or_else(|| get_env("OMNIVORE_DASHBOARD_URL"))
            .unwrap_or_default();
    }
    if out.api_key.is_none() {
        out.api_key = get_env("OMNIVORE_API_KEY");
    }
    if out.github_token.is_none() {
        out.github_token = get_env("OMNIVORE_GITHUB_TOKEN");
    }

    let gh_pr = match get_env("GITHUB_EVENT_NAME").as_deref() {
        Some("pull_request" | "pull_request_target") => {
            get_env("GITHUB_EVENT_PATH").and_then(|p| parse_github_pr_event(&p))
        }
        _ => None,
    };

    if out.branch.is_none() {
        out.branch = get_env("GITHUB_HEAD_REF")
            .or_else(|| {
                gh_pr.as_ref().and_then(|pr| {
                    non_empty_trimmed(pr.head.as_ref().and_then(|h| h.ref_name.clone()))
                })
            })
            .or_else(|| get_env("GITHUB_REF_NAME"))
            .or_else(|| get_env("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME"))
            .or_else(|| get_env("CI_COMMIT_BRANCH"))
            .or_else(|| get_env("CI_COMMIT_REF_NAME"))
            .or_else(|| get_env("BUILDKITE_BRANCH"));
    }
    if out.commit_sha.is_none() {
        // On GitHub pull_request/pull_request_target, GITHUB_SHA is the synthetic
        // merge commit; prefer pull_request.head.sha so commit statuses attach to
        // the PR head commit.
        out.commit_sha = gh_pr
            .as_ref()
            .and_then(|pr| non_empty_trimmed(pr.head.as_ref().and_then(|h| h.sha.clone())))
            .or_else(|| get_env("GITHUB_SHA"))
            .or_else(|| get_env("CI_COMMIT_SHA"))
            .or_else(|| {
                get_env("BUILDKITE_COMMIT").filter(|sha| !sha.eq_ignore_ascii_case("HEAD"))
            });
    }
    if out.github_repo.is_none() {
        out.github_repo = get_env("GITHUB_REPOSITORY");
    }
    if out.pr_number.is_none() {
        out.pr_number = gh_pr
            .as_ref()
            .and_then(|pr| pr.number)
            .filter(|&n| n > 0 && i64::try_from(n).is_ok())
            .or_else(|| get_env("CI_MERGE_REQUEST_IID").and_then(|v| parse_positive_pr_number(&v)))
            .or_else(|| {
                get_env("BUILDKITE_PULL_REQUEST").and_then(|v| parse_positive_pr_number(&v))
            });
    }
    if out.base_branch.is_none() {
        out.base_branch = get_env("GITHUB_BASE_REF")
            .or_else(|| {
                gh_pr.as_ref().and_then(|pr| {
                    non_empty_trimmed(pr.base.as_ref().and_then(|b| b.ref_name.clone()))
                })
            })
            .or_else(|| get_env("CI_MERGE_REQUEST_TARGET_BRANCH_NAME"))
            .or_else(|| get_env("BUILDKITE_PULL_REQUEST_BASE_BRANCH"));
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Split `path/to/report.xml:ANDROID_INSTRUMENTED` into `(path, Some(target))`.
///
/// Preserves existing files whose names literally contain colons (e.g., ISO
/// timestamps) and Windows drive letters like `C:\foo\report.xml`.
pub fn split_file_and_target(spec: &str) -> (PathBuf, Option<String>) {
    if Path::new(spec).exists() {
        return (PathBuf::from(spec), None);
    }
    if let Some((left, right)) = spec.rsplit_once(':')
        && !left.is_empty()
        && !right.is_empty()
        && !right.contains('/')
        && !right.contains('\\')
        && !(left.len() == 1 && left.chars().all(|c| c.is_ascii_alphabetic()))
        && coverage_target::normalize(right).is_some()
    {
        return (PathBuf::from(left), Some(right.to_string()));
    }
    (PathBuf::from(spec), None)
}

/// Ensure credentials are never sent over plaintext HTTP to non-loopback hosts.
pub fn validate_upload_transport(server: &str, has_credentials: bool) -> Result<()> {
    let parsed =
        reqwest::Url::parse(server).with_context(|| format!("Invalid server URL: {server}"))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let is_loopback = parsed.host_str().is_some_and(|h| {
                let lower = h.trim().trim_end_matches('.').to_ascii_lowercase();
                if lower == "localhost" {
                    return true;
                }
                let bare = lower.trim_start_matches('[').trim_end_matches(']');
                bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
            });
            if has_credentials && !is_loopback {
                bail!(
                    "Refusing to send API key or GitHub token over plaintext HTTP to {server}. Use https://."
                );
            }
            Ok(())
        }
        other => bail!("Unsupported URL scheme '{other}' (expected https:// or http://)"),
    }
}

#[derive(Deserialize)]
struct UploadResponse {
    id: String,
    format: String,
    line_rate: f64,
    branch_rate: f64,
    #[serde(default)]
    patch_line_rate: Option<f64>,
    #[serde(default = "default_true")]
    gate_passed: bool,
    #[serde(default)]
    warnings: Vec<String>,
}

fn default_true() -> bool {
    true
}

/// Maximum response bytes read by the CLI uploader for server JSON/error bodies.
const MAX_CLI_RESPONSE_BYTES: usize = 64 * 1024;
/// Default maximum single coverage file size read by the CLI uploader (128 MiB).
const DEFAULT_CLI_UPLOAD_BYTES: u64 = 128 * 1024 * 1024;
/// Upper safety cap on `OMNIVORE_MAX_UPLOAD_BYTES` for CLI reads (1 GiB).
const MAX_CLI_UPLOAD_BYTES_CEILING: u64 = 1024 * 1024 * 1024;
const MAX_UPLOAD_ATTEMPTS: usize = 3;
/// Upper bound on server-requested `Retry-After` delays.
const MAX_RETRY_AFTER_SECS: u64 = 60;

fn cli_max_upload_bytes() -> u64 {
    env_non_empty("OMNIVORE_MAX_UPLOAD_BYTES")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .map(|n| n.clamp(1024 * 1024, MAX_CLI_UPLOAD_BYTES_CEILING))
        .unwrap_or(DEFAULT_CLI_UPLOAD_BYTES)
}

/// HTTP status codes considered transient and safe to retry.
pub fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::TOO_MANY_REQUESTS
            | reqwest::StatusCode::INTERNAL_SERVER_ERROR
            | reqwest::StatusCode::BAD_GATEWAY
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::GATEWAY_TIMEOUT
    )
}

/// Parse an HTTP `Retry-After` header (either integer seconds or RFC 2822
/// HTTP-date) clamped to `0..=MAX_RETRY_AFTER_SECS` seconds.
pub fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if raw.is_empty() {
        return None;
    }
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        let secs = raw.parse::<u64>().unwrap_or(MAX_RETRY_AFTER_SECS);
        return Some(Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        let delta = dt.signed_duration_since(chrono::Utc::now()).num_seconds();
        let secs = u64::try_from(delta.max(0)).unwrap_or(0);
        return Some(Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)));
    }
    None
}

async fn read_upload_file_bounded(path: &Path, max_bytes: u64) -> Result<Bytes> {
    let meta = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("Failed to inspect coverage file '{}'", path.display()))?;
    if !meta.is_file() {
        bail!("Coverage path '{}' is not a regular file", path.display());
    }
    if meta.len() > max_bytes {
        bail!(
            "Coverage file '{}' is {} bytes, exceeding CLI limit of {} bytes",
            path.display(),
            meta.len(),
            max_bytes
        );
    }
    let file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("Failed to open coverage file '{}'", path.display()))?;
    let mut buf = Vec::with_capacity(usize::try_from(meta.len().min(4 * 1024 * 1024)).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .await
        .with_context(|| format!("Failed to read coverage file '{}'", path.display()))?;
    if buf.len() as u64 > max_bytes {
        bail!(
            "Coverage file '{}' exceeded CLI limit of {} bytes while reading",
            path.display(),
            max_bytes
        );
    }
    Ok(Bytes::from(buf))
}

async fn read_cli_body_capped(mut resp: reqwest::Response) -> Result<String> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .context("Failed while reading HTTP response body")?
    {
        let remaining = MAX_CLI_RESPONSE_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if buf.len() >= MAX_CLI_RESPONSE_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Execute `omnivore-dashboard upload`.
pub async fn run_upload(args: UploadArgs) -> Result<()> {
    let server = args.server.trim();
    let api_key = args
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let github_token = args
        .github_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let has_creds = api_key.is_some() || github_token.is_some();
    validate_upload_transport(server, has_creds)?;

    // Normalize server base URL, stripping any accidental query/fragment.
    let mut parsed_base =
        reqwest::Url::parse(server).with_context(|| format!("Invalid --server URL '{server}'"))?;
    parsed_base.set_query(None);
    parsed_base.set_fragment(None);
    let base_url = format!(
        "{}/api/v1/ingest/coverage",
        parsed_base.as_str().trim_end_matches('/')
    );

    // Disable redirect following so custom auth headers (X-API-Key, X-GitHub-Token)
    // can never be forwarded across origins or downgraded to plaintext HTTP.
    let client = reqwest::Client::builder()
        .user_agent(concat!("omnivore-cli/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()?;

    let project_name = args.project_name.as_deref().unwrap_or(&args.project_id);
    let max_upload_bytes = cli_max_upload_bytes();

    let mut failed = false;

    for (path, target) in &args.files {
        let body = match read_upload_file_bounded(path, max_upload_bytes).await {
            Ok(b) => b,
            Err(e) => {
                eprintln!("ERROR: {e:#}");
                failed = true;
                continue;
            }
        };

        let mut query: Vec<(&str, String)> = vec![
            ("project_id", args.project_id.clone()),
            ("project_name", project_name.to_string()),
        ];
        if let Some(ref f) = args.format {
            query.push(("format", f.clone()));
        }
        if let Some(t) = target {
            query.push(("target", t.clone()));
        }
        if let Some(ref sha) = args.commit_sha {
            query.push(("commit_sha", sha.clone()));
        }
        if let Some(ref branch) = args.branch {
            query.push(("branch", branch.clone()));
        }
        if let Some(ref repo) = args.github_repo {
            query.push(("github_repo", repo.clone()));
        }
        if let Some(pr) = args.pr_number {
            query.push(("pr_number", pr.to_string()));
        }
        if let Some(ref base) = args.base_branch {
            query.push(("base_branch", base.clone()));
        }

        let mut attempt = 0;
        let resp = loop {
            attempt += 1;
            let mut req = client.post(&base_url).query(&query).body(body.clone());
            if let Some(key) = api_key {
                req = req.header("X-API-Key", key);
            }
            if let Some(token) = github_token {
                req = req.header("X-GitHub-Token", token);
            }

            match req.send().await {
                Ok(r) if is_retryable_status(r.status()) && attempt < MAX_UPLOAD_ATTEMPTS => {
                    let status_code = r.status();
                    let default_backoff = Duration::from_secs(1u64 << (attempt - 1));
                    let backoff = if matches!(
                        status_code,
                        reqwest::StatusCode::TOO_MANY_REQUESTS
                            | reqwest::StatusCode::SERVICE_UNAVAILABLE
                    ) {
                        parse_retry_after(r.headers()).unwrap_or(default_backoff)
                    } else {
                        default_backoff
                    };
                    // Release the HTTP response/connection before sleeping.
                    drop(r);
                    eprintln!(
                        "WARN: transient HTTP {} uploading '{}', retrying in {:.1}s ({}/{})...",
                        status_code.as_u16(),
                        path.display(),
                        backoff.as_secs_f64(),
                        attempt,
                        MAX_UPLOAD_ATTEMPTS
                    );
                    tokio::time::sleep(backoff).await;
                }
                Ok(r) => break Some(r),
                Err(e) if attempt < MAX_UPLOAD_ATTEMPTS => {
                    let backoff = Duration::from_secs(1u64 << (attempt - 1));
                    eprintln!(
                        "WARN: transport error uploading '{}': {e}, retrying in {:.1}s ({}/{})...",
                        path.display(),
                        backoff.as_secs_f64(),
                        attempt,
                        MAX_UPLOAD_ATTEMPTS
                    );
                    tokio::time::sleep(backoff).await;
                }
                Err(e) => {
                    eprintln!("ERROR: failed to upload '{}': {e}", path.display());
                    failed = true;
                    break None;
                }
            }
        };

        let Some(resp) = resp else {
            continue;
        };

        let status = resp.status();
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let text = match read_cli_body_capped(resp).await {
            Ok(t) => t,
            Err(e) => {
                eprintln!(
                    "ERROR: failed reading response for {} (HTTP {}): {e}",
                    path.display(),
                    status.as_u16()
                );
                failed = true;
                continue;
            }
        };

        if status.is_redirection() {
            let dest = location.unwrap_or_else(|| "<unknown>".to_string());
            eprintln!(
                "ERROR: server returned HTTP {} redirect to {} for {} (redirects are not followed to protect credentials; update --server)",
                status.as_u16(),
                dest,
                path.display()
            );
            failed = true;
            continue;
        }

        if !status.is_success() {
            eprintln!(
                "ERROR: upload failed for {} (HTTP {}): {}",
                path.display(),
                status.as_u16(),
                text
            );
            failed = true;
            continue;
        }

        match serde_json::from_str::<UploadResponse>(&text) {
            Ok(parsed) => {
                let mut summary = format!(
                    "OK: {} [{}] id={} line={:.1}% branch={:.1}%",
                    path.display(),
                    parsed.format,
                    parsed.id,
                    parsed.line_rate * 100.0,
                    parsed.branch_rate * 100.0
                );
                if let Some(patch) = parsed.patch_line_rate {
                    summary.push_str(&format!(" patch={:.1}%", patch * 100.0));
                }
                println!("{summary}");

                for w in &parsed.warnings {
                    eprintln!("WARNING: {w}");
                }
                if args.fail_on_gate && !parsed.gate_passed {
                    eprintln!("ERROR: coverage gate failed for {}", path.display());
                    failed = true;
                }
            }
            Err(_) => {
                eprintln!(
                    "ERROR: unexpected non-JSON response (HTTP {}) from {} — check --server URL or reverse proxy auth",
                    status.as_u16(),
                    base_url
                );
                failed = true;
            }
        }
    }

    if failed {
        bail!("One or more coverage uploads or gates failed");
    }
    Ok(())
}

/// Derive a local healthcheck URL from `BIND_ADDR` (handling IPv4, IPv6, and
/// interface-specific addresses).
pub fn healthcheck_url_from_bind(bind_addr: &str) -> String {
    if let Ok(sock) = bind_addr.trim().parse::<SocketAddr>() {
        let probe_ip = match sock.ip() {
            IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            other => other,
        };
        let target = SocketAddr::new(probe_ip, sock.port());
        return format!("http://{target}/api/v1/health");
    }
    let port = bind_addr
        .rsplit_once(':')
        .map(|(_, p)| p)
        .filter(|p| p.parse::<u16>().is_ok())
        .unwrap_or("3000");
    format!("http://127.0.0.1:{port}/api/v1/health")
}

/// Execute `omnivore-dashboard healthcheck [url]` for Docker/container probes.
pub async fn run_healthcheck(explicit_url: Option<String>) -> Result<()> {
    let url = explicit_url.unwrap_or_else(|| {
        let bind = env_non_empty("BIND_ADDR").unwrap_or_else(|| "0.0.0.0:3000".to_string());
        healthcheck_url_from_bind(&bind)
    });

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(4))
        .build()?;

    let resp = client.get(&url).send().await?;
    if resp.status().is_success() {
        Ok(())
    } else {
        bail!("Healthcheck failed with HTTP {}", resp.status().as_u16())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_serve_help_and_rejects_extra_args() {
        assert_eq!(parse_args::<[&str; 0], &str>([]).unwrap(), Command::Serve);
        assert_eq!(parse_args(["serve"]).unwrap(), Command::Serve);
        assert_eq!(parse_args(["serve", "--help"]).unwrap(), Command::Help);
        assert!(parse_args(["serve", "--unknown"]).is_err());
        assert_eq!(parse_args(["--help"]).unwrap(), Command::Help);
        assert_eq!(parse_args(["upload", "--help"]).unwrap(), Command::Help);
        assert_eq!(
            parse_args(["healthcheck", "--help"]).unwrap(),
            Command::Help
        );
        assert!(parse_args(["healthcheck", "--unknown"]).is_err());
        assert_eq!(parse_args(["--version"]).unwrap(), Command::Version);
        assert_eq!(
            parse_args(["healthcheck"]).unwrap(),
            Command::Healthcheck { url: None }
        );
    }

    #[test]
    fn parses_upload_with_equals_syntax_and_multiple_files() {
        let cmd = parse_args([
            "upload",
            "--server=https://cov.example.com",
            "--project=my-app",
            "--file",
            "unit.xml:JVM_UNIT",
            "--file=android.xml:ANDROID_INSTRUMENTED",
            "--format=jacoco",
            "--pr=42",
            "--fail-on-gate",
        ])
        .unwrap();

        match cmd {
            Command::Upload(args) => {
                assert_eq!(args.server, "https://cov.example.com");
                assert_eq!(args.project_id, "my-app");
                assert_eq!(args.files.len(), 2);
                assert_eq!(
                    args.files[0],
                    (PathBuf::from("unit.xml"), Some("JVM_UNIT".into()))
                );
                assert_eq!(
                    args.files[1],
                    (
                        PathBuf::from("android.xml"),
                        Some("ANDROID_INSTRUMENTED".into())
                    )
                );
                assert_eq!(args.format.as_deref(), Some("jacoco"));
                assert_eq!(args.pr_number, Some(42));
                assert!(args.fail_on_gate);
            }
            other => panic!("Expected Upload, got {other:?}"),
        }
    }

    #[test]
    fn transport_guard_blocks_plaintext_credentials_off_loopback() {
        assert!(validate_upload_transport("https://cov.example.com", true).is_ok());
        assert!(validate_upload_transport("http://localhost:3000", true).is_ok());
        assert!(validate_upload_transport("http://127.0.0.1:3000", true).is_ok());
        assert!(validate_upload_transport("http://cov.example.com", true).is_err());
        assert!(validate_upload_transport("http://cov.example.com", false).is_ok());
    }

    #[test]
    fn healthcheck_handles_ipv4_ipv6_and_interface_bind_addrs() {
        assert_eq!(
            healthcheck_url_from_bind("0.0.0.0:3000"),
            "http://127.0.0.1:3000/api/v1/health"
        );
        assert_eq!(
            healthcheck_url_from_bind("[::]:4000"),
            "http://[::1]:4000/api/v1/health"
        );
        assert_eq!(
            healthcheck_url_from_bind("[::1]:3000"),
            "http://[::1]:3000/api/v1/health"
        );
        assert_eq!(
            healthcheck_url_from_bind("10.0.0.5:8080"),
            "http://10.0.0.5:8080/api/v1/health"
        );
    }
}
