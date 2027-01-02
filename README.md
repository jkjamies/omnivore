# Omnivore

Self-hosted, single-binary polyglot code coverage dashboard and read-only MCP server for Kover, JaCoCo, Cobertura, llvm-cov, Go coverprofile, Python coverage.py, and lcov.

Omnivore replaces heavy coverage stacks with a lightweight Rust + SQLite server: universal multi-format ingestion, per-series trend tracking, GitHub PR diff/patch coverage comments and commit-status gates, Slack/Discord/generic webhooks, on-demand source viewing, badges, coverage ratchets, a built-in CLI uploader, and a read-only `/mcp` endpoint for AI coding agents.

## Components

| Component | Language | Purpose |
|---|---|---|
| [dashboard](dashboard/) | Rust | Single binary: REST API, SQLite storage, HTMX UI, PR comments/gates, `/mcp` server, webhooks, `upload` CLI |
| [kmp-test-rig](test-rigs/kmp-test-rig/) | Kotlin | Multi-module Kotlin/JVM sample (Kover XML) |
| [android-test-rig](test-rigs/android-test-rig/) | Kotlin | Multi-module Android + Compose sample (JaCoCo XML) |
| [rust-test-rig](test-rigs/rust-test-rig/) | Rust | Rust workspace sample (native llvm-cov JSON) |
| [go-test-rig](test-rigs/go-test-rig/) | Go | Go module sample (native coverprofile & lcov) |
| [python-test-rig](test-rigs/python-test-rig/) | Python | Python package sample (native coverage.py JSON) |

## Quick Start

### 1. Run with Docker (Recommended)

```sh
docker run -d \
  --name omnivore \
  -p 127.0.0.1:3000:3000 \
  -v omnivore-data:/data \
  ghcr.io/jkjamies/omnivore:latest
# Dashboard at http://localhost:3000 | MCP at http://localhost:3000/mcp
```

Or use the included [docker-compose.yml](docker-compose.yml) (binds `127.0.0.1:3000` by default; set `OMNIVORE_BIND_IP=0.0.0.0` with auth enabled to expose remotely):

```sh
docker compose up -d
```

### Or Build & Run Locally From Source

```sh
cd dashboard
sqlite3 omnivore.db < crates/omnivore-core/schema.sql
DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo run
# Dashboard at http://localhost:3000
```

### 2. Upload Coverage From Any Language

Generate coverage with your ecosystem's native tool and upload via `omnivore-dashboard upload`, the [GitHub Action](.github/actions/upload-coverage/action.yml), or `curl`:

```sh
# Built-in CLI uploader (works in any CI: GitLab, Buildkite, Jenkins, CircleCI, local;
# reads OMNIVORE_API_KEY from the environment so secrets never appear in argv)
export OMNIVORE_API_KEY="omni_your_key_here"
omnivore-dashboard upload \
  --server https://coverage.example.com \
  --project my-app \
  --file build/reports/kover/report.xml:JVM_UNIT \
  --fail-on-gate

# Kotlin / KMP / JVM (Kover XML)
./gradlew koverXmlReport
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=kover&project_id=my-app&project_name=My+App" \
  --data-binary @build/reports/kover/report.xml

# Android / JVM (JaCoCo XML — unit or instrumented)
./gradlew :app:createDebugUnitTestCoverageReport
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=jacoco&project_id=my-app&project_name=My+App" \
  --data-binary @app/build/reports/coverage/test/debug/report.xml

# Cobertura XML (Python, .NET, JS/TS, Ruby, etc.)
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=cobertura&project_id=my-app&project_name=My+App" \
  --data-binary @cobertura.xml

# Rust / Swift / C / C++ (llvm-cov JSON)
cargo llvm-cov --json > coverage.json
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=llvm-cov&project_id=my-app&project_name=My+App" \
  --data-binary @coverage.json

# Go (native coverprofile)
go test -coverprofile=coverage.out ./...
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=go&project_id=my-app&project_name=My+App" \
  --data-binary @coverage.out

# Python (coverage.py JSON)
python3 -m coverage run -m pytest && python3 -m coverage json
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=python&project_id=my-app&project_name=My+App" \
  --data-binary @coverage.json

# lcov (C/C++, JS/TS, or any tool with lcov output)
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=lcov&project_id=my-app&project_name=My+App" \
  --data-binary @coverage.lcov
```

### 3. Connect an AI Coding Agent via Read-Only MCP (`/mcp`)

Omnivore includes a built-in, strictly read-only Streamable HTTP MCP server at `POST /mcp` authenticated with the same global or project-scoped API keys (`Authorization: Bearer <key>` or `X-API-Key`):

```json
{
  "mcpServers": {
    "omnivore": {
      "url": "http://localhost:3000/mcp",
      "headers": {
        "Authorization": "Bearer omni_your_key_here"
      }
    }
  }
}
```

Exposed read-only tools:
- `list_projects` — tracked projects, latest line/branch rates, ratchet floors, and pass/warn/fail status
- `get_project_summary` — latest series metrics, delta vs. previous snapshot, thresholds, and ratchets
- `get_uncovered_hotspots` — worst-covered files ranked by uncovered executable line count
- `get_file_uncovered_lines` — exact uncovered line numbers and compact contiguous line ranges (e.g., `12-18, 42`)
- `get_pr_patch_gaps` — persisted PR diff/patch coverage and exact uncovered changed lines for a PR

Non-MCP scripts can also fetch Markdown hotspots directly at `GET /api/v1/projects/{project_id}/hotspots.md`.

## Dashboard Setup

### Prerequisites (Source Builds)

- Rust toolchain 1.94+ (install via [rustup](https://rustup.rs/))
- `sqlite3` CLI (for creating the build-time schema DB that `sqlx` verifies queries against)

### Configuration

| Environment Variable | Required | Description |
|---|---|---|
| `DATABASE_URL` | No | SQLite connection string (default: `sqlite:omnivore.db?mode=rwc`; required at compile time) |
| `BIND_ADDR` | No | Listen address (default: `0.0.0.0:3000`) |
| `GITHUB_TOKEN` | No | GitHub PAT for source code viewing and PR comments |
| `OMNIVORE_DASHBOARD_URL` | No | Public URL for "View report" links in PR comments & webhooks |
| `GITHUB_CLIENT_ID` | No | GitHub OAuth App client ID (enables login) |
| `GITHUB_CLIENT_SECRET` | No | GitHub OAuth App client secret |
| `OMNIVORE_ADMIN_USERS` | No | Comma-separated GitHub usernames granted dashboard admin |
| `OMNIVORE_ALLOWED_USERS` | No | Comma-separated GitHub usernames allowed interactive OAuth access |
| `OMNIVORE_GITHUB_ORG` | No | GitHub org for admin resolution (org owners = admins) and viewer scoping (only active org members may log in) |
| `OMNIVORE_ALLOW_PRIVATE_WEBHOOKS` | No | Set `true` to permit private/LAN HTTP webhook destinations (default: `false`) |
| `OMNIVORE_STATIC_DIR` | No | Path to static assets (auto-detected; set explicitly in Docker) |

Snapshot retention limits (default: 30 full / 60 summary per `(project, target, source)` series) are configured in the `/settings` UI and persisted in SQLite. See [dashboard/README.md](dashboard/README.md) for the complete list of security and runtime environment variables.

### API Key Authentication

The write endpoints (`POST /api/v1/ingest/coverage`, `POST/PATCH /api/v1/projects`, and `/api/v1/webhooks`) start open on a plain localhost install (no keys, OAuth disabled, `OMNIVORE_REQUIRE_API_KEY=false`, `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=false`). Once you create your first API key, enable GitHub OAuth, or set `OMNIVORE_REQUIRE_API_KEY=true` / `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`, write endpoints fail closed (`401`) and require a valid `X-API-Key` or `Authorization: Bearer` header (any presented key header is always strictly validated):

```sh
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=kover&project_id=my-app" \
  -H "X-API-Key: omni_your_key_here" \
  --data-binary @report.xml
```

Keys can be **global** (access any project) or **project-scoped** (restricted to one project for both uploads and `/mcp` queries). Create and manage keys from the dashboard Settings page or individual project settings.

For CI, store the key as a secret (e.g., `OMNIVORE_API_KEY` in GitHub Actions). See [GitHub Actions Integration](docs/github-actions.md) for examples.

### GitHub OAuth (Optional)

Enable GitHub login by creating a [GitHub OAuth App](https://github.com/settings/developers) and setting `GITHUB_CLIENT_ID` and `GITHUB_CLIENT_SECRET`. When configured:

- Users sign in with GitHub and see a login/logout in the header
- Global settings, global webhooks, and global API keys require dashboard admin access (`OMNIVORE_ADMIN_USERS` or `OMNIVORE_GITHUB_ORG`)
- Project settings require admin/write access to the project's linked GitHub repo
- Source code viewing requires login and GitHub repo read permission (using each user's token — no shared server token needed)
- Write APIs (`ingest`, `projects` write, `webhooks`) require an API key even before the first key is created

Without OAuth configured, the dashboard runs open unless `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` is set, in which case it fails closed (`503`/`401`).

### Source Code Viewing

To see annotated source code in the dashboard:

1. Link the project to its GitHub repo via the Settings UI or API
2. Source code is fetched on-demand from GitHub when viewing file coverage — no source is embedded in reports
3. File paths are resolved automatically using the GitHub Git Trees API (single API call, cached per repo)
4. Token priority: logged-in user's OAuth token > server `GITHUB_TOKEN` env var (open mode only) > no token (public repos only)

### Hosting

The dashboard is a single binary + SQLite file. Deployment options:

- **Docker / Compose**: `docker compose up -d` using `ghcr.io/jkjamies/omnivore:latest`
- **Local development**: `cargo run` with `.env`
- **Intranet**: Deploy binary behind a reverse proxy (Nginx, Caddy; set `OMNIVORE_TRUST_PROXY=true` to read rightmost `X-Forwarded-For`)
- **Cloud**: Docker container, Fly.io, Railway, or any VPS
- **NAS**: See [Docker Deployment](docs/docker-deployment.md) for QNAP/Docker Compose setup

## Features

- **Multi-format ingestion** — Kover XML, JaCoCo XML, Cobertura XML, llvm-cov JSON, Go coverprofile, Python coverage.py JSON, lcov, and Omnivore JSON (auto-detected)
- **Per-series tracking** — `(target, source)` series keep unit, instrumented, and multi-tool reports independent, with composite line-union rollups
- **PR diff/patch coverage & merge gates** — intersects PR unified diffs with line coverage, posts/updates PR comments, publishes GitHub commit status checks, and supports `--fail-on-gate` / `fail_on_gate`
- **Read-only MCP server (`/mcp`)** — Streamable HTTP JSON-RPC endpoint exposing uncovered hotspots, exact uncovered line ranges, project summaries, and PR patch gaps to coding agents
- **Webhook alerts** — up to 20 global / 20 per-project Slack, Discord, and generic JSON webhooks on gate failures, ratchet violations, or coverage drops with DNS-pinned SSRF guards and optional HMAC-SHA256 signatures
- **Unified single-binary CLI** — `serve`, `upload` (HTTPS transport guard + automatic retries on transient errors), and `healthcheck` subcommands in one binary
- **Dashboard** — self-hosted HTMX + Chart.js frontend (zero CDN dependencies), gzip/brotli compression, nested file tree, uncovered hotspots, branch filter, dark/light theme toggle
- **Source code viewing** — on-demand GitHub source fetching with coverage annotations
- **Configurable thresholds & ratchets** — global defaults with per-project override, gradient coverage bars, and auto-advancing ratchet floors
- **Coverage badges & trend embeds** — shields.io-style SVG badges (`/badge/{project_id}`) and SVG trend charts (`/embed/{project_id}/trend`)
- **Project management** — tags/labels, pinning/favoriting, search/filter, sparkline trends
- **Activity log & system health** — recent ingest history plus uptime, DB size, snapshot count, and last ingest at `/health`
- **Data retention & export** — configurable full + summary snapshot retention, automatic pruning, Markdown/JSON report & comparison exports
- **GitHub OAuth & API keys** — optional login with repo-derived roles, ChaCha20-Poly1305 encrypted session tokens, global or project-scoped API keys
- **Docker support** — multi-arch GHCR images (`linux/amd64`, `linux/arm64`), non-root runtime, built-in `HEALTHCHECK`, Docker Compose

## Documentation

- [Dashboard Architecture & Security Model](dashboard/README.md)
- [Dashboard Developer Guide](dashboard/CLAUDE.md)
- [Security Policy](SECURITY.md)
- [Contributing Guide](CONTRIBUTING.md)
- [GitHub Actions Integration Guide](docs/github-actions.md)
- [lcov Integration Guide](docs/lcov-integration.md)
- [llvm-cov Integration Guide](docs/llvm-cov-integration.md)
- [Docker Deployment](docs/docker-deployment.md)
- [GitHub OAuth Design](docs/github-oauth-design.md)
- [Features](docs/features.md)
- [Roadmap](docs/roadmap.md)

## License & Copyright

Copyright (c) 2026 jkjamies.

Licensed under the **GNU Affero General Public License v3.0 (`AGPL-3.0-only`)**. See [LICENSE](LICENSE) and [NOTICE](NOTICE) for full terms. Any modified version distributed or offered over a network must preserve copyright notices and make the complete corresponding source code available under AGPL-3.0.