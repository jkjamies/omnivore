# Omnivore

Self-hosted, single-binary polyglot code coverage dashboard for Kover, JaCoCo, llvm-cov, Go coverprofile, Python coverage.py, and lcov.

Omnivore replaces heavy coverage stacks with a lightweight Rust + SQLite server: universal multi-format ingestion, per-series trend tracking, GitHub PR comments, on-demand source viewing, badges, and coverage ratchets.

## Components

| Component | Language | Purpose |
|---|---|---|
| [dashboard](dashboard/) | Rust | REST API, SQLite storage, HTMX frontend, PR comments |
| [kmp-test-rig](test-rigs/kmp-test-rig/) | Kotlin | Multi-module Kotlin/JVM sample (Kover XML) |
| [android-test-rig](test-rigs/android-test-rig/) | Kotlin | Multi-module Android + Compose sample (JaCoCo XML) |
| [rust-test-rig](test-rigs/rust-test-rig/) | Rust | Rust workspace sample (native llvm-cov JSON) |
| [go-test-rig](test-rigs/go-test-rig/) | Go | Go module sample (native coverprofile & lcov) |
| [python-test-rig](test-rigs/python-test-rig/) | Python | Python package sample (native coverage.py JSON) |

## Quick Start

### 1. Run the Dashboard

```sh
cd dashboard
sqlite3 omnivore.db < crates/omnivore-core/schema.sql
DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo run
# Dashboard at http://localhost:3000
```

Or create a `.env` file in the `dashboard/` directory:

```env
DATABASE_URL=sqlite:omnivore.db?mode=rwc
GITHUB_TOKEN=ghp_your_token_here  # Optional: enables source code viewing
```

Then run `cargo run`.

### 2. Upload Coverage From Any Language

Generate coverage with your ecosystem's native tool and POST it to `/api/v1/ingest/coverage`:

```sh
# Kotlin / KMP / JVM (Kover XML)
./gradlew koverXmlReport
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=kover&project_id=my-app&project_name=My+App" \
  --data-binary @build/reports/kover/report.xml

# Android / JVM (JaCoCo XML — unit or instrumented)
./gradlew :app:createDebugUnitTestCoverageReport
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=jacoco&project_id=my-app&project_name=My+App" \
  --data-binary @app/build/reports/coverage/test/debug/report.xml

# Android instrumented tests (tracked as an independent series)
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=jacoco&target=ANDROID_INSTRUMENTED&project_id=my-app&project_name=My+App" \
  --data-binary @app/build/reports/coverage/androidTest/debug/connected/report.xml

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

## Dashboard Setup

### Prerequisites

- Rust toolchain (install via [rustup](https://rustup.rs/))
- `sqlite3` CLI (for creating the build-time schema DB that `sqlx` verifies queries against)

### Configuration

| Environment Variable | Required | Description |
|---|---|---|
| `DATABASE_URL` | Yes | SQLite connection string |
| `BIND_ADDR` | No | Listen address (default: `0.0.0.0:3000`) |
| `GITHUB_TOKEN` | No | GitHub PAT for source code viewing and PR comments |
| `OMNIVORE_DASHBOARD_URL` | No | Public URL for "View report" links in PR comments |
| `OMNIVORE_RETENTION_FULL` | No | Full snapshots to keep per project+target+source series (default: 30) |
| `OMNIVORE_RETENTION_SUMMARY` | No | Summary-only snapshots to keep beyond full (default: 60) |
| `GITHUB_CLIENT_ID` | No | GitHub OAuth App client ID (enables login) |
| `GITHUB_CLIENT_SECRET` | No | GitHub OAuth App client secret |
| `OMNIVORE_ADMIN_USERS` | No | Comma-separated GitHub usernames granted dashboard admin |
| `OMNIVORE_GITHUB_ORG` | No | GitHub org for admin resolution (org owners = dashboard admins) |
| `OMNIVORE_STATIC_DIR` | No | Path to static assets (set automatically in Docker) |

See [dashboard/README.md](dashboard/README.md) for the complete list of security and runtime environment variables.

### API Key Authentication

The ingest endpoint supports optional API key authentication. While no keys exist, the endpoint is open — once you create your first key (via the Settings page), all uploads require a valid `X-API-Key` header (set `OMNIVORE_REQUIRE_API_KEY=true` to fail closed unconditionally):

```sh
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=kover&project_id=my-app" \
  -H "X-API-Key: omni_your_key_here" \
  --data-binary @report.xml
```

Keys can be **global** (upload to any project) or **project-scoped** (restricted to one project). Create and manage keys from the dashboard Settings page or individual project settings.

For CI, store the key as a secret (e.g., `OMNIVORE_API_KEY` in GitHub Actions). See [GitHub Actions Integration](docs/github-actions.md) for examples.

### GitHub OAuth (Optional)

Enable GitHub login by creating a [GitHub OAuth App](https://github.com/settings/developers) and setting `GITHUB_CLIENT_ID` and `GITHUB_CLIENT_SECRET`. When configured:

- Users sign in with GitHub and see a login/logout in the header
- Global settings and API keys require dashboard admin access (`OMNIVORE_ADMIN_USERS` or `OMNIVORE_GITHUB_ORG`)
- Project settings require admin/write access to the project's linked GitHub repo
- Source code fetching uses each user's GitHub token (no shared server token needed)

Without OAuth configured, the dashboard runs open (no auth).

### Source Code Viewing

To see annotated source code in the dashboard:

1. Link the project to its GitHub repo via the API
2. Source code is fetched on-demand from GitHub when viewing file coverage — no source is embedded in reports
3. File paths are resolved automatically using the GitHub Git Trees API (single API call, cached per repo)
4. Token priority: logged-in user's OAuth token > server `GITHUB_TOKEN` env var (open mode only) > no token (public repos only)

### Project Settings

After uploading coverage, configure project metadata via the API:

```sh
# Link to GitHub repo + set source root for path mapping
curl -X PATCH "http://localhost:3000/api/v1/projects/my-project" \
  -H "Content-Type: application/json" \
  -d '{"github_repo": "owner/repo", "source_root": "app/src/main/kotlin"}'
```

### Hosting

The dashboard is a single binary + SQLite file. Deployment options:

- **Local development**: `cargo run` with `.env`
- **Intranet**: Deploy binary behind a reverse proxy (Nginx, Caddy)
- **Cloud**: Docker container, Fly.io, Railway, or any VPS
- **NAS**: See [Docker Deployment](docs/docker-deployment.md) for QNAP/Docker Compose setup

## Features

- **Multi-format ingestion** — Kover XML, JaCoCo XML, llvm-cov JSON, Go coverprofile, Python coverage.py JSON, lcov, and Omnivore JSON (auto-detected)
- **Per-series tracking** — `(target, source)` series keep unit, instrumented, and multi-tool reports independent, with composite line-union rollups
- **PR comments** — posts coverage summary with delta to GitHub pull requests
- **Dashboard** — HTMX frontend with coverage trends (Chart.js), nested file tree, uncovered hotspots, dark/light theme toggle
- **Source code viewing** — on-demand GitHub source fetching with coverage annotations
- **Configurable thresholds & ratchets** — global defaults with per-project override, gradient coverage bars, and auto-advancing ratchet floors
- **Coverage badges** — shields.io-style SVG badges for READMEs (`/badge/{project_id}`)
- **Trend embeds** — embeddable SVG trend charts for wikis, Notion, READMEs (`/embed/{project_id}/trend`)
- **Project management** — tags/labels, pinning/favoriting, search/filter, sparkline trends
- **Activity log & system health** — recent ingest history plus uptime, DB size, snapshot count, and last ingest at `/health`
- **Data retention** — configurable full + summary snapshot retention, automatic pruning
- **Export reports** — Markdown/JSON, single snapshot or two-snapshot comparison
- **GitHub OAuth & API keys** — optional login with repo-derived roles, encrypted session tokens, global or project-scoped CI upload keys
- **Docker support** — multi-stage Dockerfile, non-root runtime, Docker Compose, QNAP deployment

## Documentation

- [Dashboard Architecture & Security Model](dashboard/README.md)
- [Dashboard Developer Guide](dashboard/CLAUDE.md)
- [CI/CD Integration (GitHub Actions)](.github/workflows/coverage.yml)
- [GitHub Actions Integration Guide](docs/github-actions.md)
- [Docker Deployment](docs/docker-deployment.md)
- [GitHub OAuth Design](docs/github-oauth-design.md)
- [Feature Tiers](docs/features.md)
- [Roadmap](docs/roadmap.md)

## License

Apache-2.0