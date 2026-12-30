//! CLI argument parsing and subcommands (`serve`, `upload`, `healthcheck`).
//!
//! Keeps `omnivore-dashboard` as a single self-contained binary with zero extra
//! CLI crate dependencies:
//! - `omnivore-dashboard` / `omnivore-dashboard serve`: run the HTTP server
//! - `omnivore-dashboard upload ...`: upload coverage reports from any CI or local shell
//! - `omnivore-dashboard healthcheck [url]`: probe `/api/v1/health` (used by Docker HEALTHCHECK)

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::PathBuf;
use std::time::Duration;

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
  --commit <SHA>           Commit SHA (auto-detected from common CI env vars if omitted)
  --github-repo <O/R>      GitHub owner/repo slug for PR comments & commit status
  --pr <NUMBER>            Pull request number
  --base-branch <NAME>     Base branch for PR delta comparison (default: main)
  --fail-on-gate           Exit with code 1 if the server reports gate_passed: false
";

/// Parse CLI arguments (excluding argv[0]).
pub fn parse_args<I, S>(args: I) -> Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let raw: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    if raw.is_empty() {
        return Ok(Command::Serve);
    }

    match raw[0].as_str() {
        "serve" => Ok(Command::Serve),
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" | "version" => Ok(Command::Version),
        "healthcheck" => Ok(Command::Healthcheck {
            url: raw.get(1).cloned(),
        }),
        "upload" => parse_upload_args(&raw[1..]).map(|a| Command::Upload(Box::new(a))),
        other => bail!("Unknown subcommand '{other}'. Run with --help for usage."),
    }
}

fn parse_upload_args(args: &[String]) -> Result<UploadArgs> {
    let mut out = UploadArgs::default();
    let mut i = 0;

    while i < args.len() {
        let flag = args[i].as_str();
        let next = |idx: &mut usize, name: &str| -> Result<String> {
            *idx += 1;
            args.get(*idx)
                .cloned()
                .with_context(|| format!("Missing value for {name}"))
        };

        match flag {
            "-h" | "--help" => {
                println!("{HELP_TEXT}");
                std::process::exit(0);
            }
            "--server" | "-s" => out.server = next(&mut i, "--server")?,
            "--project" | "--project-id" | "-p" => out.project_id = next(&mut i, "--project")?,
            "--project-name" => out.project_name = Some(next(&mut i, "--project-name")?),
            "--file" | "-f" => {
                let val = next(&mut i, "--file")?;
                out.files.push(split_file_and_target(&val));
            }
            "--format" => out.format = Some(next(&mut i, "--format")?),
            "--api-key" => out.api_key = Some(next(&mut i, "--api-key")?),
            "--github-token" => out.github_token = Some(next(&mut i, "--github-token")?),
            "--branch" => out.branch = Some(next(&mut i, "--branch")?),
            "--commit" | "--commit-sha" => out.commit_sha = Some(next(&mut i, "--commit")?),
            "--github-repo" => out.github_repo = Some(next(&mut i, "--github-repo")?),
            "--pr" | "--pr-number" => {
                let v = next(&mut i, "--pr")?;
                out.pr_number = Some(
                    v.parse::<u64>()
                        .with_context(|| format!("Invalid --pr value '{v}'"))?,
                );
            }
            "--base-branch" => out.base_branch = Some(next(&mut i, "--base-branch")?),
            "--fail-on-gate" => out.fail_on_gate = true,
            other => bail!("Unknown upload flag '{other}'. Run with --help for usage."),
        }
        i += 1;
    }

    if out.server.trim().is_empty() {
        out.server = env_non_empty("OMNIVORE_SERVER")
            .or_else(|| env_non_empty("OMNIVORE_DASHBOARD_URL"))
            .unwrap_or_default();
    }
    if out.api_key.is_none() {
        out.api_key = env_non_empty("OMNIVORE_API_KEY");
    }
    if out.github_token.is_none() {
        out.github_token = env_non_empty("OMNIVORE_GITHUB_TOKEN");
    }
    if out.branch.is_none() {
        out.branch = env_non_empty("GITHUB_HEAD_REF")
            .or_else(|| env_non_empty("GITHUB_REF_NAME"))
            .or_else(|| env_non_empty("CI_COMMIT_BRANCH"))
            .or_else(|| env_non_empty("BUILDKITE_BRANCH"));
    }
    if out.commit_sha.is_none() {
        out.commit_sha = env_non_empty("GITHUB_SHA")
            .or_else(|| env_non_empty("CI_COMMIT_SHA"))
            .or_else(|| env_non_empty("BUILDKITE_COMMIT"));
    }
    if out.github_repo.is_none() {
        out.github_repo = env_non_empty("GITHUB_REPOSITORY");
    }

    if out.server.trim().is_empty() {
        bail!("--server (or OMNIVORE_SERVER) is required");
    }
    if out.project_id.trim().is_empty() {
        bail!("--project is required");
    }
    if out.files.is_empty() {
        bail!("At least one --file <PATH[:TARGET]> is required");
    }

    Ok(out)
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Split `path/to/report.xml:ANDROID_INSTRUMENTED` into `(path, Some(target))`,
/// preserving Windows drive letters like `C:\foo\report.xml` when no target is appended.
pub fn split_file_and_target(spec: &str) -> (PathBuf, Option<String>) {
    if let Some((left, right)) = spec.rsplit_once(':')
        && !left.is_empty()
        && !right.is_empty()
        && !right.contains('/')
        && !right.contains('\\')
        && !(left.len() == 1 && left.chars().all(|c| c.is_ascii_alphabetic()))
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
            let is_loopback =
                matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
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

/// Execute `omnivore-dashboard upload`.
pub async fn run_upload(args: UploadArgs) -> Result<()> {
    let has_creds = args.api_key.is_some() || args.github_token.is_some();
    validate_upload_transport(&args.server, has_creds)?;

    let client = reqwest::Client::builder()
        .user_agent(concat!("omnivore-cli/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()?;

    let base_url = format!(
        "{}/api/v1/ingest/coverage",
        args.server.trim_end_matches('/')
    );
    let project_name = args.project_name.as_deref().unwrap_or(&args.project_id);

    let mut failed = false;

    for (path, target) in &args.files {
        let body = tokio::fs::read(path)
            .await
            .with_context(|| format!("Failed to read coverage file '{}'", path.display()))?;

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

        let mut req = client.post(&base_url).query(&query).body(body);
        if let Some(ref key) = args.api_key {
            req = req.header("X-API-Key", key);
        }
        if let Some(ref token) = args.github_token {
            req = req.header("X-GitHub-Token", token);
        }

        let resp = req
            .send()
            .await
            .with_context(|| format!("Failed to upload '{}'", path.display()))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();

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

        if let Ok(parsed) = serde_json::from_str::<UploadResponse>(&text) {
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
        } else {
            println!("OK: {} (HTTP {})", path.display(), status.as_u16());
        }
    }

    if failed {
        bail!("One or more coverage uploads or gates failed");
    }
    Ok(())
}

/// Execute `omnivore-dashboard healthcheck [url]` for Docker/container probes.
pub async fn run_healthcheck(explicit_url: Option<String>) -> Result<()> {
    let url = explicit_url.unwrap_or_else(|| {
        let bind = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:3000".to_string());
        let port = bind.rsplit_once(':').map(|(_, p)| p).unwrap_or("3000");
        format!("http://127.0.0.1:{port}/api/v1/health")
    });

    let client = reqwest::Client::builder()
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
    fn parses_default_serve_and_help() {
        assert_eq!(parse_args::<[&str; 0], &str>([]).unwrap(), Command::Serve);
        assert_eq!(parse_args(["serve"]).unwrap(), Command::Serve);
        assert_eq!(parse_args(["--help"]).unwrap(), Command::Help);
        assert_eq!(parse_args(["--version"]).unwrap(), Command::Version);
        assert_eq!(
            parse_args(["healthcheck"]).unwrap(),
            Command::Healthcheck { url: None }
        );
    }

    #[test]
    fn parses_upload_with_multiple_files_and_targets() {
        let cmd = parse_args([
            "upload",
            "--server",
            "https://cov.example.com",
            "--project",
            "my-app",
            "--file",
            "unit.xml:JVM_UNIT",
            "--file",
            "android.xml:ANDROID_INSTRUMENTED",
            "--format",
            "jacoco",
            "--pr",
            "42",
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
}
