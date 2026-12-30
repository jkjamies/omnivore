# Omnivore Dashboard

REST API server and web frontend for coverage data storage, visualization, and PR integration.

## Quick Start

```sh
# Create the build-time schema database (sqlx checks queries at compile time)
sqlite3 omnivore.db < crates/omnivore-core/schema.sql

# Build and run
DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo run

# Dashboard available at http://localhost:3000
```

## Configuration

All configuration is via environment variables:

| Variable | Default | Description |
|---|---|---|
| `DATABASE_URL` | `sqlite:omnivore.db?mode=rwc` | SQLite connection string |
| `BIND_ADDR` | `0.0.0.0:3000` | Server bind address |
| `RUST_LOG` | `info` | Log level (tracing filter) |
| `GITHUB_TOKEN` | — | GitHub token for PR comments and fallback source fetching |
| `OMNIVORE_DASHBOARD_URL` | — | Public URL for "View report" links in PR comments & webhooks |
| `GITHUB_CLIENT_ID` | — | GitHub OAuth App client ID (enables login) |
| `GITHUB_CLIENT_SECRET` | — | GitHub OAuth App client secret |
| `OMNIVORE_GITHUB_SCOPES` | `read:user,read:org` | OAuth scopes requested at login. Add `repo` only if you need the source view for private repositories |
| `OMNIVORE_ADMIN_USERS` | — | Comma-separated GitHub usernames who are dashboard admins |
| `OMNIVORE_GITHUB_ORG` | — | GitHub org for admin resolution (org owners = dashboard admins) |
| `OMNIVORE_COOKIE_SECURE` | *(auto)* | Force the `Secure` flag on auth cookies. Defaults to on when `OMNIVORE_DASHBOARD_URL` is `https://` |
| `OMNIVORE_REQUIRE_API_KEY` | `false` | Require `X-API-Key` or `Authorization: Bearer` on all write endpoints and `/mcp`, even before any key exists |
| `OMNIVORE_CORS_ORIGINS` | *(same-origin)* | Comma-separated allowed origins, or `*` for any |
| `OMNIVORE_MAX_UPLOAD_BYTES` | `33554432` | Maximum accepted ingest body (32 MiB) |
| `OMNIVORE_RATCHET_BRANCHES` | `main,master` | Branches whose snapshots may raise a project's ratchet floor |
| `OMNIVORE_RATCHET_REQUIRE_BRANCH` | `false` | When `true`, uploads with no branch never raise a project's ratchet floor |
| `OMNIVORE_SECRET_KEY` | — | Encrypts session GitHub tokens and webhook secrets at rest, and signs CSRF tokens so they survive a restart |
| `OMNIVORE_REQUIRE_LOGIN_TO_VIEW` | `false` | Require login to browse coverage, an API key for `/mcp`, and an API key or browser session for `hotspots.md` |
| `OMNIVORE_ALLOW_PROJECT_AUTOCREATE` | `true` | Let ingest create a project it has not seen before |
| `OMNIVORE_ALLOW_PRIVATE_WEBHOOKS` | `false` | Allow private/LAN HTTP webhook destinations (blocked by default as an SSRF guard) |
| `OMNIVORE_INGEST_RATE_LIMIT` | `60` | Ingest requests per minute per client (0 disables) |
| `OMNIVORE_STATIC_DIR` | *(auto)* | Path to static assets directory (auto-detected beside binary, `./static`, or compile-time path) |

Snapshot retention limits (default: 30 full / 60 summary per `(project, target, source)` series) are configured via the `/settings` UI and persisted in SQLite.

## Security model

The dashboard has two independent access-control mechanisms. Understand both
before exposing an instance beyond localhost.

**Read access (browsing) — GitHub OAuth.** Set `GITHUB_CLIENT_ID` and
`GITHUB_CLIENT_SECRET` to enable login. Without them the dashboard runs fully
open by design: anyone who can reach the port can browse every project.

Once OAuth is on:

- Project settings, deletion, webhooks, and API-key management require **write access to
  the project's linked GitHub repository** (admin/maintain/write), or dashboard
  admin. A project with no linked repository is admin-only.
- Global settings, global webhooks, and global API keys require **dashboard admin**, which comes
  from `OMNIVORE_ADMIN_USERS` or `OMNIVORE_GITHUB_ORG`. If neither is set, no
  one is an admin.
- The on-demand source view requires a login, because it spends a GitHub token
  and caches the result.
- By default coverage *numbers* remain readable without logging in; set
  `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` to require login for browsing coverage
  pages, an API key for `/mcp`, and an API key or browser session for `hotspots.md`.

**Write access (uploads) — API keys.** For backwards compatibility, ingest and
the project write API are open while no API key exists in the database. Create
a key on the Settings page and every write endpoint starts requiring `X-API-Key`
or `Authorization: Bearer <key>`. Set `OMNIVORE_REQUIRE_API_KEY=true` to fail
closed from the start — recommended for anything reachable from a network you do
not control, and it also prevents deleting the last key from silently reopening
the instance.

**Serving over HTTPS.** Set `OMNIVORE_DASHBOARD_URL` to your `https://` URL so
auth cookies are issued with the `Secure` flag, or set `OMNIVORE_COOKIE_SECURE`
explicitly. Session cookies are `HttpOnly` and `SameSite=Lax`.

**GitHub tokens & webhook secrets.** Set `OMNIVORE_SECRET_KEY` to encrypt stored
session tokens and webhook HMAC secrets at rest (ChaCha20-Poly1305). Without it
they are stored in plaintext and the database file is a credential store.

Keep `OMNIVORE_GITHUB_SCOPES` as narrow as your use requires; adding `repo`
grants read *and write* on every private repository the user can reach.

**Startup banner.** The server logs its effective posture on every boot — who
can read, who can write, and whether tokens are encrypted. Check it after any
configuration change.

**Hardening checklist for an exposed instance:**

```sh
OMNIVORE_REQUIRE_API_KEY=true          # no anonymous uploads, ever
OMNIVORE_ALLOW_PROJECT_AUTOCREATE=false # projects must be created deliberately
OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true    # coverage is not world-readable
OMNIVORE_SECRET_KEY=...                # encrypt session tokens & webhook secrets
OMNIVORE_ADMIN_USERS=you               # someone must be able to administer it
GITHUB_CLIENT_ID=... GITHUB_CLIENT_SECRET=...
OMNIVORE_DASHBOARD_URL=https://...     # implies Secure cookies
```

## API Endpoints

### Coverage Ingestion

```
POST /api/v1/ingest/coverage
```

Universal ingestion endpoint. Accepts omnivore JSON, lcov, llvm-cov, Go coverprofile, Python coverage.py, Cobertura XML, and JaCoCo/Kover XML formats.

**Authentication**: API key via `X-API-Key` or `Authorization: Bearer <key>` header. While no keys exist in the database, the endpoint is open; once a key is created (Settings page), all uploads require a valid key. Set `OMNIVORE_REQUIRE_API_KEY=true` to require one unconditionally. Keys can be global or project-scoped; a project-scoped key may only write to its own project.

**Auto-detection**: The format is detected from the content. Override with `?format=omnivore|lcov|llvm-cov|go|python|cobertura|kover|jacoco`.

**Target & provenance**: Every snapshot records both a `target` (execution environment — `JVM_UNIT`, `ANDROID_INSTRUMENTED`, …) and a `source` (the tool that produced it — `kover`, `jacoco`, `llvm-cov`, `go`, `python-coverage`, `lcov`, …). Trends and retention are keyed on the `(target, source)` pair, so coverage from different tools for the same target keeps independent history and never mixes. JaCoCo/Kover XML doesn't encode its execution environment, so it defaults to `JVM_UNIT`; override with `?target=` (e.g. `?target=ANDROID_INSTRUMENTED`).

**Omnivore JSON** (generic native JSON schema):
```sh
curl -X POST http://localhost:3000/api/v1/ingest/coverage \
  -H "Content-Type: application/json" \
  --data-binary @omnivore-report.json
```

**Go coverprofile**:
```sh
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?\
format=go&project_id=my-app&project_name=My+App&\
commit_sha=abc123&branch=main" \
  --data-binary @coverage.out
```

**Python coverage.py**:
```sh
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?\
format=python&project_id=my-app&project_name=My+App&\
commit_sha=abc123&branch=main" \
  --data-binary @coverage.json
```

**lcov** (C/C++, JS/TS):
```sh
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?\
format=lcov&project_id=my-app&project_name=My+App&\
commit_sha=abc123&branch=main" \
  --data-binary @coverage.lcov
```

**llvm-cov** (Rust, Swift):
```sh
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?\
format=llvm-cov&project_id=my-app&project_name=My+App&\
commit_sha=abc123&branch=main" \
  --data-binary @llvm-cov-export.json
```

**Kover / JaCoCo XML** (Kotlin, Android, JVM — from `./gradlew koverXmlReport` or a JaCoCo `report.xml`):
```sh
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?\
format=kover&project_id=my-app&project_name=My+App&\
commit_sha=abc123&branch=main" \
  --data-binary @build/reports/kover/report.xml
# Use format=jacoco for reports produced directly by JaCoCo.
# Override the target when the report isn't from JVM unit tests, e.g. &target=ANDROID_INSTRUMENTED
```

**With PR comment** (any format):
```sh
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?\
format=kover&project_id=my-app&project_name=My+App&\
github_repo=owner/repo&pr_number=42&base_branch=main" \
  -H "Content-Type: application/xml" \
  -H "X-GitHub-Token: ghp_xxxxx" \
  --data-binary @build/reports/kover/report.xml
```

The `X-GitHub-Token` header is the recommended way to post PR comments: the
comment is written with the caller's own credentials (in CI, the workflow's
`GITHUB_TOKEN`). The server's own `GITHUB_TOKEN` is used as a fallback **only**
when `github_repo` matches the repository the project is linked to — otherwise
any caller who could reach the ingest endpoint could make the dashboard comment
on any repository the server's token can write to.

### Coverage Queries

`latest` and `trend` report a single `(target, source)` **series**. A project
often has several — unit and instrumented tests, or the same target measured by
both JaCoCo and Kover — and mixing them produces a trend line that alternates
between unrelated measurements. Select one with `?target=` and/or `?source=`:

```sh
curl "http://localhost:3000/api/v1/coverage/my-app/trend?target=JVM_UNIT&source=kover"
```

With exactly one series the parameters are optional. When the filters match more
than one, the endpoint returns `300 Multiple Choices` rather than picking
arbitrarily; call `/series` to see the options. The badge behaves the same way
and renders "unknown" instead of guessing.

| Method | Path | Description |
|---|---|---|
| `GET` | `/api/v1/projects` | List all projects |
| `POST` | `/api/v1/projects` | Create a project |
| `PATCH` | `/api/v1/projects/{project_id}` | Update project settings |
| `GET` | `/api/v1/projects/{project_id}/hotspots.md` | Plain-Markdown uncovered hotspots report |
| `GET` | `/api/v1/coverage/{project_id}/latest` | Latest snapshot for one series |
| `GET` | `/api/v1/coverage/{project_id}/trend?limit=30` | Trend data for one series |
| `GET` | `/api/v1/coverage/{project_id}/series` | List the `(target, source)` series a project has |
| `GET/POST` | `/api/v1/webhooks` | List or create webhooks (`DELETE /api/v1/webhooks/{id}`) |
| `POST` | `/mcp` | Read-only Streamable HTTP MCP JSON-RPC endpoint |
| `GET` | `/api/v1/health` | Health check |

### Web Pages

| Path | Description |
|---|---|
| `/` | Project list with sparklines, pinning, tags, activity log |
| `/projects/{id}` | Coverage stats, trend chart, hotspots, file tree, activity log |
| `/projects/{id}/files/{path}` | Source code with line-level coverage annotations |
| `/projects/{id}/settings` | GitHub repo, source root, thresholds, ratchet, tags, API keys, webhooks |
| `/settings` | Global thresholds, retention policy, API keys, webhooks (admin-only when OAuth enabled) |
| `/health` | System health (uptime, DB size, snapshots, last ingest) |
| `/badge/{project_id}` | Shields.io-style SVG coverage badge |
| `/embed/{project_id}/trend` | Embeddable SVG trend chart |
| `/auth/login` | Redirect to GitHub OAuth (only when configured) |
| `/auth/callback` | OAuth callback — creates session |
| `/auth/logout` | Destroy session, clear cookie |
| `/auth/me` | Auth status + current user info (JSON) |

## PR Comment Integration

The dashboard can post coverage summaries as comments on GitHub pull requests. Comments include:

- Coverage summary table (line rate, branch rate, file count)
- Delta comparison against the base branch
- Status badge (passing/warning/failing)
- Collapsible file breakdown showing regressions first
- Link to the full report on the dashboard

### How It Works

1. CI uploads coverage with PR metadata via query params
2. Dashboard ingests the snapshot and stores it
3. Dashboard looks up the latest snapshot on the base branch for comparison
4. Generates a Markdown comment and posts it via the GitHub API
5. On subsequent pushes, the existing comment is updated (not duplicated)

### GitHub Token

The token needs `pull-requests: write` permission for PR comments (and `statuses: write` for commit status merge gates). Provide it either:
- **Per-request** via `X-GitHub-Token` header (recommended for CI — use `${{ secrets.GITHUB_TOKEN }}`)
- **Server-wide** via `GITHUB_TOKEN` environment variable

## Badges & Embeds

### Coverage Badge

Shields.io-style SVG badge showing current coverage:

```
https://your-dashboard.com/badge/{project_id}
```

**Query params**: `?metric=line|branch` `?target=JVM_UNIT` `?source=kover`

A project with more than one series (say, unit and instrumented tests, or
JaCoCo and Kover measuring the same target) must name one, or the badge reads
"unknown":

```markdown
![Coverage](https://your-dashboard.com/badge/my-project?target=JVM_UNIT&source=kover)
```

**Usage in Markdown**:
```markdown
![Coverage](https://your-dashboard.com/badge/my-project)
```

**Usage in HTML**:
```html
<img src="https://your-dashboard.com/badge/my-project" alt="Coverage">
```

### Trend Embed

Embeddable SVG trend chart showing coverage over time. Pure SVG — works in Notion, GitHub wikis, READMEs, iframes, anywhere.

```
https://your-dashboard.com/embed/{project_id}/trend
```

**Query params**:

| Param | Default | Description |
|---|---|---|
| `limit` | `30` | Number of data points |
| `metric` | `line` | `line` or `branch` |
| `target` | — | Series target (e.g., `JVM_UNIT`, `ANDROID_INSTRUMENTED`) |
| `source` | — | Series source (e.g., `kover`, `jacoco`, `llvm-cov`) |
| `width` | `400` | Width in pixels |
| `height` | `120` | Height in pixels |
| `theme` | `light` | `light` or `dark` |

The chart shows one series. If `target`/`source` match several, it shows the
one uploaded to most recently; name both to pin it.

**Usage in Markdown** (GitHub README, wiki):
```markdown
![Coverage Trend](https://your-dashboard.com/embed/my-project/trend)
![Dark Trend](https://your-dashboard.com/embed/my-project/trend?theme=dark&width=600&height=200)
```

**Usage in HTML / Notion**:
```html
<img src="https://your-dashboard.com/embed/my-project/trend?width=600&height=180" alt="Coverage Trend">
```

**Usage in iframe**:
```html
<iframe src="https://your-dashboard.com/embed/my-project/trend?width=800&height=250" width="800" height="250" frameborder="0"></iframe>
```

## Deployment

See [Docker Deployment](../docs/docker-deployment.md) for full Docker/Docker Compose/QNAP setup.

```sh
docker build -t omnivore-dashboard .
docker run -d -p 3000:3000 -v omnivore-data:/data omnivore-dashboard
```

### Fly.io / Railway / Render

Set these environment variables:
- `DATABASE_URL` — use a persistent volume for SQLite
- `BIND_ADDR` — typically `0.0.0.0:3000` (or `0.0.0.0:$PORT` for Railway)
- `GITHUB_TOKEN` — for PR comments
- `OMNIVORE_DASHBOARD_URL` — the public URL of the deployment

## Development

```sh
# Build (needs tables for sqlx compile-time checks)
DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo build

# Test
DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo test

# Run with debug logging
RUST_LOG=debug DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo run
```

If building from a clean checkout, create the build-time schema database first (`sqlite3 omnivore.db < crates/omnivore-core/schema.sql`) so `sqlx` can verify queries at compile time.

## Read-Only MCP Server (`/mcp`)

The dashboard serves a stateless, read-only Streamable HTTP MCP endpoint at `POST /mcp` (authenticated with `Authorization: Bearer <key>` or `X-API-Key` when API keys or `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` are active). Exposed tools:

- `list_projects`
- `get_project_summary`
- `get_uncovered_hotspots`
- `get_file_uncovered_lines`
- `get_pr_patch_gaps`

Plain-Markdown hotspots are also available at `GET /api/v1/projects/{project_id}/hotspots.md`.

## Webhooks

Configure global or project-scoped Slack, Discord, or generic JSON webhooks from `/settings` or `/projects/{project_id}/settings` (or via `GET/POST /api/v1/webhooks` and `DELETE /api/v1/webhooks/{id}`). Supported events: `gate_failed`, `ratchet_violated`, `coverage_drop`, `all`. Optional secrets sign payloads with `X-Omnivore-Signature-256: sha256=<hex>`.

Private/loopback webhook destinations are blocked by default; set `OMNIVORE_ALLOW_PRIVATE_WEBHOOKS=true` to allow internal LAN URLs.

## Single-Binary CLI

```sh
omnivore-dashboard [serve]         # Start the dashboard & MCP server (default)
omnivore-dashboard upload --help   # Upload coverage from any CI or local shell
omnivore-dashboard healthcheck     # Probe /api/v1/health (used by Docker HEALTHCHECK)
```

## License

Copyright (c) 2026 jkjamies. Licensed under `AGPL-3.0-only` — see [LICENSE](../LICENSE) and [NOTICE](../NOTICE).
