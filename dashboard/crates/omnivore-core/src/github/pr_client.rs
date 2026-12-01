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
        Self {
            token,
            api_base: api_base.unwrap_or_else(|| "https://api.github.com".into()),
            http: crate::http_client().clone(),
        }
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
                .http
                .get(&url)
                .header("Authorization", format!("Bearer {}", self.token))
                .header("Accept", "application/vnd.github+json")
                .header("User-Agent", "omnivore-dashboard")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .send()
                .await
                .map_err(|e| format!("GitHub API request failed: {e}"))?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(format!("GitHub API returned {status}: {body}"));
            }

            let comments: Vec<CommentListItem> = resp
                .json()
                .await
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

    async fn create_comment(
        &self,
        repo: &str,
        pr_number: u64,
        body: &str,
    ) -> Result<(), String> {
        let url = format!(
            "{}/repos/{}/issues/{}/comments",
            self.api_base, repo, pr_number
        );

        let resp = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "omnivore-dashboard")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&CommentBody {
                body: body.to_string(),
            })
            .send()
            .await
            .map_err(|e| format!("GitHub API request failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("GitHub API returned {status}: {body}"));
        }

        Ok(())
    }

    async fn update_comment(
        &self,
        repo: &str,
        comment_id: i64,
        body: &str,
    ) -> Result<(), String> {
        let url = format!(
            "{}/repos/{}/issues/comments/{}",
            self.api_base, repo, comment_id
        );

        let resp = self
            .http
            .patch(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "omnivore-dashboard")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&CommentBody {
                body: body.to_string(),
            })
            .send()
            .await
            .map_err(|e| format!("GitHub API request failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("GitHub API returned {status}: {body}"));
        }

        Ok(())
    }
}

#[derive(Deserialize)]
struct CommentListItem {
    id: i64,
    body: Option<String>,
}
