# Features

Tracks implemented and planned capabilities in Omnivore. All built features are included in the single AGPL-3.0-only binary.

## Built

| Category | Feature |
|---|---|
| Ingestion | Multi-format ingestion: Kover XML, JaCoCo XML, Cobertura XML, llvm-cov JSON, Go coverprofile, Python coverage.py JSON, lcov, Omnivore JSON (auto-detected) |
| Ingestion | Provenance tracking — `source` (tool) decoupled from `target` (environment); trends/retention keyed per `(target, source)` |
| Ingestion | Unified CLI uploader (`omnivore-dashboard upload`) and reusable GitHub Action (`.github/actions/upload-coverage/`) |
| PR & CI Gates | GitHub PR comments on ingest (coverage summary, delta vs. base branch, file breakdown) |
| PR & CI Gates | PR diff / patch coverage (intersects unified diff hunks with line coverage, persisted for queries) |
| PR & CI Gates | GitHub Commit Status checks + ingest-time `gate_passed` enforcement (`fail_on_gate` / `--fail-on-gate`) |
| PR & CI Gates | Coverage ratchet (auto-advancing floor per series, main-line branches only) |
| AI / Agents | Read-only Streamable HTTP MCP server (`POST /mcp`) with 5 tools (`list_projects`, `get_project_summary`, `get_uncovered_hotspots`, `get_file_uncovered_lines`, `get_pr_patch_gaps`) |
| AI / Agents | Plain-Markdown hotspots endpoint (`GET /api/v1/projects/{id}/hotspots.md`) |
| Notifications | Outbound Slack, Discord, and generic JSON webhooks (`gate_failed`, `ratchet_violated`, `coverage_drop`, `all`) with SSRF guard and optional HMAC-SHA256 signing |
| Dashboard | Self-hosted HTMX + Chart.js + D3.js UI (zero CDN assets), dark/light theme, keyboard shortcuts, search/filter, tags, sparklines |
| Dashboard | Nested file tree, uncovered hotspots, branch filter, historical deltas, on-demand GitHub source viewer |
| Dashboard | Configurable global and per-project thresholds, retention limits, and Markdown/JSON report & comparison exports |
| Embeds & Health | SVG coverage badges (`/badge/{project_id}`), SVG trend embeds (`/embed/{project_id}/trend`), `/health` & container `healthcheck` subcommand |
| Security | GitHub OAuth login, repo-derived permissions, explicit admin resolution (`OMNIVORE_ADMIN_USERS` / `OMNIVORE_GITHUB_ORG`), global & project-scoped API keys |
| Security | Opt-in ChaCha20-Poly1305 session & webhook secret encryption (`OMNIVORE_SECRET_KEY`), CSRF protection, CSP/CORS headers, ingest rate limiting, startup posture banner |
| Packaging | Multi-arch GHCR Docker image (`ghcr.io/jkjamies/omnivore`), root `docker-compose.yml`, release binary tarballs + SHA256SUMS |

## Planned / Backlog

- Color-coded tags (structured tag format)
- GitHub Checks API inline annotations on PR "Files changed"
- GitLab MR / Bitbucket PR integration
- Server-persisted per-user project pinning
- Per-project retention overrides

## Security-Relevant Defaults

Both access controls default to **open**, and they are independent of each other so a five-minute local trial works out of the box. Hardening before exposing beyond localhost:

| Control | Default | Closed by |
|---|---|---|
| Reading (browse coverage) | Open | `GITHUB_CLIENT_ID`/`SECRET` + `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` |
| Writing & `/mcp` | Open until the first API key exists | `OMNIVORE_REQUIRE_API_KEY=true` (or any API key; `/mcp` also closes under `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`) |
| Project creation | Automatic on first upload | `OMNIVORE_ALLOW_PROJECT_AUTOCREATE=false` |
| Session & webhook secrets at rest | Plaintext | `OMNIVORE_SECRET_KEY` |
| Outbound webhooks | HTTPS public hosts only | `OMNIVORE_ALLOW_PRIVATE_WEBHOOKS=true` (to allow private/LAN) |
| Dashboard admin | Nobody | `OMNIVORE_ADMIN_USERS` or `OMNIVORE_GITHUB_ORG` |

See [dashboard/README.md](../dashboard/README.md#security-model) for the full security model.
