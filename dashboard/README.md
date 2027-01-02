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
| `OMNIVORE_ALLOWED_USERS` | — | Comma-separated GitHub usernames allowed interactive OAuth access (restricts logins alongside `OMNIVORE_GITHUB_ORG` and `OMNIVORE_ADMIN_USERS`) |
| `OMNIVORE_GITHUB_ORG` | — | GitHub org for admin resolution (org owners = dashboard admins) and viewer restriction (only active org members may log in) |
| `OMNIVORE_COOKIE_SECURE` | *(auto)* | Force the `Secure` flag on auth cookies (and enable `Strict-Transport-Security` HSTS). Defaults to on when `OMNIVORE_DASHBOARD_URL` is `https://` |
| `OMNIVORE_REQUIRE_API_KEY` | `false` | Require `X-API-Key` or `Authorization: Bearer` on all write endpoints and `/mcp`, even before any key exists |
| `OMNIVORE_CORS_ORIGINS` | *(same-origin)* | Comma-separated allowed origins (or `*` for any); also checked by `POST /mcp` `Origin` validation |
| `OMNIVORE_MAX_UPLOAD_BYTES` | `33554432` | Maximum accepted ingest body (server default: 32 MiB; CLI `upload` default: 128 MiB) |
| `OMNIVORE_RATCHET_BRANCHES` | `main,master` | Branches whose snapshots may raise a project's ratchet floor |
| `OMNIVORE_RATCHET_REQUIRE_BRANCH` | `false` | When `true`, uploads with no branch never raise a project's ratchet floor |
| `OMNIVORE_SECRET_KEY` | — | Encrypts session GitHub tokens and webhook secrets at rest, and signs CSRF / OAuth state cookies so they survive a restart (use a high-entropy key such as `openssl rand -hex 32`) |
| `OMNIVORE_SECRET_KEY_PREVIOUS` | — | Comma-separated previous `OMNIVORE_SECRET_KEY` values tried during decryption and CSRF / OAuth state verification for zero-downtime key rotation (use comma-free keys) |
| `OMNIVORE_REQUIRE_LOGIN_TO_VIEW` | `false` | Require login to browse coverage, an API key for write endpoints & `/mcp`, and an API key or browser session for `hotspots.md` (fails closed `503`/`401` if OAuth is not configured) |
| `OMNIVORE_ALLOW_PROJECT_AUTOCREATE` | `true` | Let ingest create a project it has not seen before |
| `OMNIVORE_ALLOW_PRIVATE_WEBHOOKS` | `false` | Allow private/LAN HTTP webhook destinations (blocked by default as an SSRF guard) |
| `OMNIVORE_INGEST_RATE_LIMIT` | `60` | Requests per minute per client for ingest (`0` disables ingest throttling only; non-zero values also serve as fallback for `/mcp`; fails closed `429` at 10,000 tracked clients). Webhook test buttons and `/auth/*` use a fixed `30`/min cap |
| `OMNIVORE_MCP_RATE_LIMIT` | `60` | Requests per minute per client for `/mcp` (counted per batch item; falls back to non-zero `OMNIVORE_INGEST_RATE_LIMIT` if unset) |
| `OMNIVORE_HOTSPOTS_RATE_LIMIT` | `60` | Requests per minute per client for `hotspots.md` (`0` disables) |
| `OMNIVORE_TRUST_PROXY` | `false` | Honor the rightmost valid IP in `X-Forwarded-For` for rate limiting behind a trusted reverse proxy (ignored by default to prevent header spoofing) |
| `OMNIVORE_DB_MAX_CONNECTIONS` | `8` | Maximum SQLite connection pool size for file-backed databases (clamped `2`–`32`; `:memory:` always uses `1`) |
| `OMNIVORE_STATIC_DIR` | *(auto)* | Path to static assets directory (auto-detected beside binary, `./static`, or compile-time path) |

Snapshot retention limits (default: 30 full / 60 summary per `(project, target, source)` series) are configured via the `/settings` UI and persisted in SQLite.

## Security model

The dashboard has two access-control mechanisms — GitHub OAuth for browser sessions and API keys for machine clients — both designed to start with zero configuration on `localhost` and fail closed once enabled. Understand both before exposing an instance beyond localhost.

**Read access (browsing) — GitHub OAuth.** Set `GITHUB_CLIENT_ID` and
`GITHUB_CLIENT_SECRET` to enable login. Without them the dashboard runs open by
design unless `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` is set, in which case the
server **fails closed** (`503 Service Unavailable` on UI/read/settings routes,
`401 Unauthorized` on machine APIs, `/mcp`, and `hotspots.md`).

Once OAuth is on:

- **Viewer scoping:** When `OMNIVORE_GITHUB_ORG` or `OMNIVORE_ALLOWED_USERS` is
  configured, interactive OAuth sign-ins, view sessions, source reads, and
  project writes are restricted to active members of `OMNIVORE_GITHUB_ORG`,
  users in `OMNIVORE_ALLOWED_USERS`, or dashboard admins (`OMNIVORE_ADMIN_USERS`).
- Project settings, deletion, webhooks, and API-key management require **write access to
  the project's linked GitHub repository** (admin/maintain/write) plus viewer-policy
  scoping, or dashboard admin. A project with no linked repository is admin-only. Re-pointing a
  project's linked `github_repo` to a different repository requires **dashboard
  admin** (or a global API key via `PATCH /api/v1/projects/{id}`), preventing a
  single-repo collaborator or project-scoped key from hijacking repository
  ownership or redirecting server `GITHUB_TOKEN` access.
- Global settings, global webhooks, and global API keys require **dashboard admin**, which comes
  from `OMNIVORE_ADMIN_USERS` or `OMNIVORE_GITHUB_ORG`. If neither is set, no
  one is an admin.
- The on-demand source view (`/api/v1/source/...`) requires a login and verifies
  **GitHub repository read permission** (or dashboard admin; unlinked projects
  with embedded source require dashboard admin when no org/allowlist is set)
  before serving GitHub-fetched, cached, or embedded `source_content`.
  `GET /api/v1/coverage/{project_id}/latest` always strips embedded
  `sourceContent` from `files_json`.
- By default coverage *numbers* remain readable without logging in; set
  `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` to require login for browsing coverage
  pages, an API key for `/mcp`, and an API key or browser session for `hotspots.md`.

**Write access (uploads, project mutations, webhooks API) — API keys.** On a
plain local install (no OAuth, `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=false`,
`OMNIVORE_REQUIRE_API_KEY=false`, and zero API keys in SQLite), write endpoints
accept unauthenticated requests so a local trial works immediately. Write
endpoints (`POST /api/v1/ingest/coverage`, `POST /api/v1/projects`,
`PATCH /api/v1/projects/{id}`, and `/api/v1/webhooks`) **fail closed (`401`)** as
soon as **any** of the following is true:

- at least one API key exists in SQLite,
- `OMNIVORE_REQUIRE_API_KEY=true`,
- GitHub OAuth is configured (`GITHUB_CLIENT_ID` + `GITHUB_CLIENT_SECRET`), or
- `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`.

Any presented `X-API-Key` or `Authorization` header is strictly validated even in
open mode (malformed, empty, or revoked headers are rejected with `401`). Set
`OMNIVORE_REQUIRE_API_KEY=true` explicitly for exposed instances so deleting the
last key can never reopen a non-OAuth deployment.

**Serving over HTTPS.** Set `OMNIVORE_DASHBOARD_URL` to your `https://` URL so
auth cookies are issued with the `Secure` flag (`__Host-` OAuth state cookie)
and responses include `Strict-Transport-Security: max-age=31536000; includeSubDomains`,
or set `OMNIVORE_COOKIE_SECURE=true` explicitly. Session cookies are `HttpOnly`
and `SameSite=Lax`. Responses also carry strict `script-src 'self'` CSP,
`X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY` (omitted on
`/embed/{project_id}/trend`, which sets `frame-ancestors *; sandbox`),
`Referrer-Policy`, `Permissions-Policy`, and `Cross-Origin-Opener-Policy`, plus
automatic gzip/brotli compression.

**GitHub tokens & webhook secrets.** Set `OMNIVORE_SECRET_KEY` (a high-entropy
random value such as `openssl rand -hex 32`) to encrypt stored session tokens
and webhook HMAC secrets at rest (ChaCha20-Poly1305) and persist CSRF / OAuth
state signing keys across restarts. Without it they are stored in plaintext and
the database file is a credential store. To rotate keys without invalidating
existing encrypted rows, move the old key(s) into `OMNIVORE_SECRET_KEY_PREVIOUS`
(comma-separated) while setting the new `OMNIVORE_SECRET_KEY`.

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
OMNIVORE_GITHUB_ORG=your-org           # or OMNIVORE_ALLOWED_USERS=alice,bob
GITHUB_CLIENT_ID=... GITHUB_CLIENT_SECRET=...
OMNIVORE_DASHBOARD_URL=https://...     # implies Secure cookies + HSTS
# OMNIVORE_TRUST_PROXY=true            # only when behind a trusted reverse proxy
```

## API Endpoints

### Coverage Ingestion

```
POST /api/v1/ingest/coverage
```

Universal ingestion endpoint. Accepts omnivore JSON, lcov, llvm-cov, Go coverprofile, Python coverage.py, Cobertura XML, and JaCoCo/Kover XML formats.

**Authentication**: API key via `X-API-Key` or `Authorization: Bearer <key>` header. Open only when no keys exist, OAuth is disabled, `OMNIVORE_REQUIRE_API_KEY=false`, and `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=false`; otherwise fails closed with `401`. Keys can be global or project-scoped; a project-scoped key may only write to its own project.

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
| `PATCH` | `/api/v1/projects/{project_id}` | Update project settings (`github_repo`, `source_root`) |
| `GET` | `/api/v1/projects/{project_id}/hotspots.md` | Plain-Markdown uncovered hotspots report (`?limit=20&target=&source=`) |
| `GET` | `/api/v1/source/{project_id}/files/{*file_path}` | HTMX source code fragment (`Cache-Control: no-store, private`) |
| `GET` | `/api/v1/coverage/{project_id}/latest` | Latest snapshot for one series |
| `GET` | `/api/v1/coverage/{project_id}/trend?limit=30` | Trend data for one series |
| `GET` | `/api/v1/coverage/{project_id}/series` | List the `(target, source)` series a project has |
| `GET/POST` | `/api/v1/webhooks` | List (URLs masked) or create webhooks |
| `DELETE` | `/api/v1/webhooks/{webhook_id}` | Delete a webhook |
| `POST` | `/mcp` | Read-only Streamable HTTP MCP JSON-RPC endpoint (`GET` returns `405 Allow: POST`) |
| `GET` | `/api/v1/health` | Health check (`200 OK` healthy, `503 Service Unavailable` if SQLite is unreachable) |

### Web Pages

| Path | Description |
|---|---|
| `/` | Project list with sparklines, pinning, tags, activity log |
| `/projects/{id}` | Coverage stats, trend chart, hotspots, file tree, activity log |
| `/projects/{id}/export/report` | Export Markdown or JSON report (`?format=md\|json&current=<id>&baseline=<id>`) |
| `/projects/{id}/files/{path}` | Source code with line-level coverage annotations |
| `/projects/{id}/settings` | GitHub repo, source root, thresholds, ratchet, tags, API keys, webhooks |
| `/settings` | Global thresholds, retention policy, API keys, webhooks (admin-only when OAuth enabled) |
| `/health` | System health (`503` when degraded; uptime, DB size, snapshots, last ingest) |
| `/badge/{project_id}` | Shields.io-style SVG coverage badge |
| `/embed/{project_id}/trend` | Embeddable SVG trend chart (`frame-ancestors *; sandbox` for iframes) |
| `/auth/login` | Redirect to GitHub OAuth (only when configured) |
| `/auth/callback` | OAuth callback — creates session |
| `POST /auth/logout` | Destroy session, clear cookies (`POST`-only; CSRF-protected when OAuth enabled) |
| `/auth/me` | Auth status + current user info (JSON) |

## PR Comment Integration

The dashboard can post coverage summaries as comments on GitHub pull requests and publish GitHub Commit Status checks (`omnivore/coverage (<target>)`). Comments include:

- Coverage summary table (line rate, branch rate, file count)
- PR diff / patch coverage over changed executable lines (persisted for `/mcp` queries)
- Delta comparison against the base branch
- Status badge using the project's effective thresholds (default: >= 80% passing, >= 50% warning)
- Collapsible file breakdown showing regressions first
- Link to the full report on the dashboard

### How It Works

1. CI uploads coverage with PR metadata via query params
2. Dashboard ingests the snapshot and stores it
3. Dashboard looks up the latest snapshot on the base branch for comparison and computes PR diff/patch coverage when a GitHub token is available
4. Generates a Markdown comment and posts it via the GitHub API (plus a commit status check when `commit_sha` is present)
5. On subsequent pushes, each `(target, source)` series updates its own existing comment in-place (not duplicated)

### GitHub Token

The token needs `pull-requests: write` permission for PR comments (and `statuses: write` for commit status merge gates). Provide it either:
- **Per-request** via `X-GitHub-Token` header (recommended for CI — use `${{ secrets.GITHUB_TOKEN }}`)
- **Server-wide** via `GITHUB_TOKEN` environment variable (used only when `github_repo` matches the repository already configured on the project, so callers cannot direct the server's token at arbitrary repos)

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
docker run -d -p 127.0.0.1:3000:3000 -v omnivore-data:/data omnivore-dashboard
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

The dashboard serves a stateless, read-only Streamable HTTP MCP endpoint at `POST /mcp` (`GET /mcp` returns `405 Method Not Allowed` with `Allow: POST`), authenticated with `Authorization: Bearer <key>` or `X-API-Key` when API keys exist, `OMNIVORE_REQUIRE_API_KEY=true`, or `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`. Requests are bounded to 64 KiB (enforced after `Origin`, auth, and rate-limit checks), support JSON-RPC 2.0 batches up to 20 items (charged per item against rate limits), and enforce DNS-rebinding `Origin` checks. Exposed tools:

- `list_projects`
- `get_project_summary`
- `get_uncovered_hotspots`
- `get_file_uncovered_lines`
- `get_pr_patch_gaps`

Plain-Markdown hotspots are also available at `GET /api/v1/projects/{project_id}/hotspots.md` (`?limit=20&target=&source=`).

## Webhooks

Configure up to **20 global** and **20 per-project** Slack, Discord, or generic JSON webhooks from `/settings` or `/projects/{project_id}/settings` (or via `GET/POST /api/v1/webhooks` and `DELETE /api/v1/webhooks/{id}`; `GET` returns masked URLs). Supported events: `gate_failed`, `ratchet_violated`, `coverage_drop`, `all` (default: `gate_failed,ratchet_violated`). Optional signing secrets (up to 512 bytes) sign payloads with `X-Omnivore-Signature-256: sha256=<hex>`.

Private/loopback webhook destinations and redirects are blocked by default with DNS pinning and a 3-second DNS resolution timeout; set `OMNIVORE_ALLOW_PRIVATE_WEBHOOKS=true` to allow internal LAN URLs.

## Single-Binary CLI

```sh
omnivore-dashboard [serve]         # Start the dashboard & MCP server (default)
omnivore-dashboard upload --help   # Upload coverage from any CI or local shell
omnivore-dashboard healthcheck     # Probe /api/v1/health (used by Docker HEALTHCHECK)
```

`omnivore-dashboard upload` refuses to send `--api-key` or `--github-token` over plaintext HTTP off-loopback, disables redirects, automatically retries transient `429`/5xx/transport errors (up to 3 attempts with exponential backoff), and auto-detects CI metadata from `OMNIVORE_SERVER`/`OMNIVORE_DASHBOARD_URL`, `OMNIVORE_API_KEY`, `OMNIVORE_GITHUB_TOKEN`, and GitHub Actions / GitLab CI / Buildkite environment variables.

## License

Copyright (c) 2026 jkjamies. Licensed under `AGPL-3.0-only` — see [LICENSE](../LICENSE) and [NOTICE](../NOTICE).
