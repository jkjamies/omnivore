use super::comment::COMMENT_MARKER;
use crate::validation::is_valid_repo_slug;
use serde::{Deserialize, Serialize};

/// GitHub API client for posting PR comments.
///
/// Uses the GitHub REST API v3. Requires a personal access token or
/// GitHub App token with `pull_requests:write` permission.
#[derive(Clone)]
pub struct GitHubClient {
    token: String,
    api_base: String,
    http: reqwest::Client,
}

#[derive(Serialize)]
struct CommentBody {
    body: String,
}

impl GitHubClient {
    /// Create a new client.
    /// - `token`: GitHub token (PAT or `GITHUB_TOKEN` from Actions)
    /// - `api_base`: defaults to `https://api.github.com` if None
    pub fn new(token: String, api_base: Option<String>) -> Self {
        let base = api_base
            .unwrap_or_else(|| "https://api.github.com".into())
            .trim_end_matches('/')
            .to_string();
        Self {
            token,
            api_base: base,
            http: crate::http_client().clone(),
        }
    }

    fn with_github_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "omnivore-dashboard")
            .header("X-GitHub-Api-Version", "2022-11-28")
    }

    /// Post or update a coverage comment on a PR using the default marker.
    pub async fn post_or_update_comment(
        &self,
        repo: &str,
        pr_number: u64,
        body: &str,
    ) -> Result<(), String> {
        self.post_or_update_comment_with_marker(repo, pr_number, body, COMMENT_MARKER)
            .await
    }

    /// Post or update a coverage comment on a PR identified by `marker`.
    ///
    /// Series-scoped markers prevent separate targets (e.g., unit + instrumented)
    /// or monorepo packages from overwriting each other's PR comments.
    pub async fn post_or_update_comment_with_marker(
        &self,
        repo: &str,
        pr_number: u64,
        body: &str,
        marker: &str,
    ) -> Result<(), String> {
        // `repo` is interpolated straight into the API path. Reject anything
        // that isn't a plain `owner/name` so a caller can't smuggle extra path
        // segments and retarget the request at a different endpoint.
        if !is_valid_repo_slug(repo) {
            return Err(format!("Invalid repository slug: {repo}"));
        }

        // Try to find an existing Omnivore comment for this marker
        let existing_id = self.find_existing_comment(repo, pr_number, marker).await?;

        match existing_id {
            Some(comment_id) => {
                self.update_comment(repo, comment_id, body).await?;
                tracing::info!("Updated existing PR comment {comment_id} on {repo}#{pr_number}");
            }
            None => {
                self.create_comment(repo, pr_number, body).await?;
                tracing::info!("Created new PR comment on {repo}#{pr_number}");
            }
        }

        Ok(())
    }

    /// Find an existing comment containing `marker`, paginating up to 500 comments.
    async fn find_existing_comment(
        &self,
        repo: &str,
        pr_number: u64,
        marker: &str,
    ) -> Result<Option<i64>, String> {
        for page in 1..=5 {
            let url = format!(
                "{}/repos/{}/issues/{}/comments?per_page=100&page={page}",
                self.api_base, repo, pr_number
            );

            let resp = self
                .with_github_headers(self.http.get(&url))
                .send()
                .await
                .map_err(|e| format!("GitHub API request failed: {e}"))?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = read_error_snippet(resp).await;
                return Err(format!("GitHub API returned {status}: {body}"));
            }

            let bytes = read_body_capped(resp, MAX_PR_API_BYTES).await?;
            let comments: Vec<CommentListItem> = serde_json::from_slice(&bytes)
                .map_err(|e| format!("Failed to parse comments: {e}"))?;

            if let Some(found) = comments
                .iter()
                .find(|c| c.body.as_deref().unwrap_or("").contains(marker))
                .map(|c| c.id)
            {
                return Ok(Some(found));
            }

            if comments.len() < 100 {
                break;
            }
        }

        Ok(None)
    }

    async fn create_comment(&self, repo: &str, pr_number: u64, body: &str) -> Result<(), String> {
        let url = format!(
            "{}/repos/{}/issues/{}/comments",
            self.api_base, repo, pr_number
        );

        let resp = self
            .with_github_headers(self.http.post(&url))
            .json(&CommentBody {
                body: body.to_string(),
            })
            .send()
            .await
            .map_err(|e| format!("GitHub API request failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = read_error_snippet(resp).await;
            return Err(format!("GitHub API returned {status}: {body}"));
        }

        Ok(())
    }

    async fn update_comment(&self, repo: &str, comment_id: i64, body: &str) -> Result<(), String> {
        let url = format!(
            "{}/repos/{}/issues/comments/{}",
            self.api_base, repo, comment_id
        );

        let resp = self
            .with_github_headers(self.http.patch(&url))
            .json(&CommentBody {
                body: body.to_string(),
            })
            .send()
            .await
            .map_err(|e| format!("GitHub API request failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = read_error_snippet(resp).await;
            return Err(format!("GitHub API returned {status}: {body}"));
        }

        Ok(())
    }

    /// Fetch added/modified line numbers per file for a pull request.
    ///
    /// Paginates `/repos/{repo}/pulls/{pr_number}/files` up to 500 files.
    pub async fn get_pr_changed_lines(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<(String, Vec<i32>)>, String> {
        if !is_valid_repo_slug(repo) {
            return Err(format!("Invalid repository slug: {repo}"));
        }

        let mut changed = Vec::new();
        for page in 1..=5 {
            let url = format!(
                "{}/repos/{}/pulls/{}/files?per_page=100&page={page}",
                self.api_base, repo, pr_number
            );

            let resp = self
                .with_github_headers(self.http.get(&url))
                .send()
                .await
                .map_err(|e| format!("GitHub API request failed: {e}"))?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = read_error_snippet(resp).await;
                return Err(format!("GitHub API returned {status}: {body}"));
            }

            let bytes = read_body_capped(resp, MAX_PR_API_BYTES).await?;
            let files: Vec<PrFileItem> = serde_json::from_slice(&bytes)
                .map_err(|e| format!("Failed to parse PR files: {e}"))?;

            let count = files.len();
            for file in files {
                if file.status.as_deref() == Some("removed") {
                    continue;
                }
                if let Some(patch) = file.patch.as_deref() {
                    let lines = super::diff::parse_added_lines_from_patch(patch);
                    if !lines.is_empty() {
                        changed.push((file.filename, lines));
                    }
                }
            }

            if count < 100 {
                break;
            }
            if page == 5 {
                tracing::warn!(
                    %repo,
                    pr_number,
                    "PR has 500 or more changed files; patch coverage may be truncated at the 500-file pagination ceiling"
                );
            }
        }

        Ok(changed)
    }

    /// Post a GitHub Commit Status check (`POST /repos/{repo}/statuses/{sha}`).
    ///
    /// `state` should be `"success"`, `"failure"`, `"error"`, or `"pending"`.
    pub async fn post_commit_status(
        &self,
        repo: &str,
        sha: &str,
        state: &str,
        description: &str,
        target_url: Option<&str>,
        context: &str,
    ) -> Result<(), String> {
        if !is_valid_repo_slug(repo) {
            return Err(format!("Invalid repository slug: {repo}"));
        }
        if !matches!(state, "success" | "failure" | "error" | "pending") {
            return Err(format!("Invalid commit status state: {state}"));
        }
        let sha = sha.trim();
        if sha.len() < 7 || sha.len() > 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("Invalid commit SHA: {sha}"));
        }

        // GitHub truncates/rejects commit status descriptions longer than 140 chars.
        let desc: String = description.chars().take(140).collect();

        let url = format!("{}/repos/{}/statuses/{}", self.api_base, repo, sha);
        let payload = CommitStatusBody {
            state: state.to_string(),
            description: desc,
            target_url: target_url.map(String::from),
            context: context.to_string(),
        };

        let resp = self
            .with_github_headers(self.http.post(&url))
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("GitHub API request failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = read_error_snippet(resp).await;
            return Err(format!("GitHub API returned {status}: {body}"));
        }

        Ok(())
    }
}

const MAX_PR_API_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

async fn read_body_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(format!(
            "GitHub API response exceeded {max_bytes}-byte limit"
        ));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Failed to read GitHub API response: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "GitHub API response exceeded {max_bytes}-byte limit"
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_error_snippet(mut resp: reqwest::Response) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if buf.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[derive(Deserialize)]
struct CommentListItem {
    id: i64,
    body: Option<String>,
}

#[derive(Deserialize)]
struct PrFileItem {
    filename: String,
    status: Option<String>,
    patch: Option<String>,
}

#[derive(Serialize)]
struct CommitStatusBody {
    state: String,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_url: Option<String>,
    context: String,
}
