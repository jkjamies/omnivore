# dashboard

Rust workspace providing the Omnivore single-binary server (`omnivore-dashboard`): REST API, HTMX UI, read-only MCP server, outbound webhooks, and CLI uploader.

## Structure

```
crates/
  omnivore-core/       Library — models, 8 coverage formats (7 parser modules), SQLite storage, GitHub client, diff coverage, webhooks, crypto
  omnivore-server/     Binary (omnivore-dashboard) — Axum web/API/MCP server + `serve` / `upload` / `healthcheck` CLI
```

## Build & Test

```sh
# DATABASE_URL is required: sqlx checks every query!/query_as! macro against a
# real database at compile time, so the tables must already exist. Create them
# from the shared schema — do NOT try to "run the server once" first, since the
# server cannot be built without this.
sqlite3 omnivore.db < crates/omnivore-core/schema.sql

DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo build
DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo clippy --all-targets -- -D warnings
DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo test --all-targets
```

`crates/omnivore-core/schema.sql` is the single source of truth for table
creation: `Database::run_migrations` executes it via `include_str!` at startup,
the Dockerfile applies it to build the sqlx check database, and CI does the
same. Guarded `ALTER TABLE` migrations for older deployments stay in
`run_migrations`; **a new column must be added in both places.**

**Tests must not set process environment variables.** `cargo test` runs
`#[tokio::test]`s concurrently in one process, and the request handlers read
configuration from the environment, so a test that flips a variable changes
behaviour for every test in flight at that moment. Where a test needs a
non-default setting, plumb it through the type instead —
`Database::with_project_autocreate` is the pattern. Tests that specifically
verify env parsing must serialize behind a process-wide mutex.

Binary name: `omnivore-dashboard`
License: **AGPL-3.0-only**

## Key Dependencies

| Dependency | Version | Purpose |
|---|---|---|
| axum | 0.8 | Web framework |
| sqlx | 0.9 | Async SQLite (compile-time checked queries, tokio runtime) |
| tokio | 1.x | Async runtime (`rt-multi-thread`, `macros`, `net`, `time`, `sync`, `signal`, `fs`, `io-util`) |
| serde / serde_json | 1.x | JSON serialization |
| quick-xml | 0.42 | JaCoCo / Kover / Cobertura XML parsing (no DTD/entity resolution) |
| chrono | 0.4 | DateTime handling |
| uuid | 1.x | Snapshot and entity IDs (v4) |
| tower-http | 0.7 | CORS, tracing, static file serving, security headers |
| thiserror | 2.x | Error types |
| askama | 0.16 | Compile-time checked HTML templating |
| reqwest | 0.13 | HTTP client (GitHub API, OAuth, webhooks, CLI upload) |
| axum-extra | 0.12 | Cookie extraction for session management |
| chacha20poly1305 | 0.11 | At-rest encryption for session tokens & webhook secrets |
| tracing | 0.1 | Structured logging |

## API Endpoints

| Method | Path | Description |
|---|---|---|
| GET | `/api/v1/health` | Health check (`status`, `version`, `uptime_seconds`, `project_count`, `snapshot_count`, `last_ingest`, `db_size`) |
| GET | `/api/v1/projects` | List all projects |
| POST | `/api/v1/projects` | Create project (body: `{id, name, description?, github_repo?, source_root?, line_threshold?, branch_threshold?, line_warn_threshold?, branch_warn_threshold?}`) |
| PATCH | `/api/v1/projects/{project_id}` | Update project settings (body: `{github_repo?, source_root?}`) |
| GET | `/api/v1/projects/{project_id}/hotspots.md` | Plain-Markdown uncovered hotspots report |
| POST | `/api/v1/ingest/coverage` | Universal ingest — Kover, JaCoCo, Cobertura, llvm-cov, Go coverprofile, Python coverage.py, lcov, or Omnivore JSON (auto-detects or `?format=`; accepts `?target=` override) |
| GET | `/api/v1/coverage/{project_id}/latest` | Latest snapshot for one `(target, source)` series (`?target=`, `?source=`; strips embedded `sourceContent`) |
| GET | `/api/v1/coverage/{project_id}/trend?limit=30` | Coverage trend (`TrendPoint`s) for one series (`?target=`, `?source=`) |
| GET | `/api/v1/coverage/{project_id}/series` | List the project's `(target, source)` series |
| GET / POST | `/api/v1/webhooks` | List or create outbound webhooks (`DELETE /api/v1/webhooks/{id}`) |
| POST | `/mcp` | Read-only Streamable HTTP MCP JSON-RPC 2.0 server (`GET /mcp` returns 405) |

`latest` and `trend` are per series. With one series the selectors are optional;
when they match several, the endpoint returns **`300 Multiple Choices`** instead
of picking one (`/series` lists the options). The badge renders "unknown" in
that case. The trend embed, being an image, charts the series uploaded to most
recently instead (`resolve_series_or_newest`).

### PR Comment, Diff Coverage & Merge Gates

Pass `github_repo`, `pr_number`, and optional `base_branch` (default: `main`) alongside an upload. GitHub token is supplied via `X-GitHub-Token` (preferred in CI) or server-side `GITHUB_TOKEN` (used as a fallback **only** when `github_repo` matches the project's linked repository). `github_repo` is validated with `omnivore_core::validation::is_valid_repo_slug` before interpolation.

When a PR diff is available, Omnivore intersects added/modified lines with snapshot line coverage, persists per-PR patch gaps in `pr_patch_coverage` (pruned after 30 days) for MCP queries, posts/updates a marker-based PR comment, publishes a GitHub commit status check, and returns `gate_passed` in the ingest JSON response.

## Database

SQLite. Table creation lives in `crates/omnivore-core/schema.sql`; column-add migrations for existing deployments are guarded `ALTER TABLE`s in `run_migrations`.

Connection pool: default max `8` for file-backed DBs (configurable `2`–`32` via `OMNIVORE_DB_MAX_CONNECTIONS`; `:memory:` always uses `1`), opened with `SqliteConnectOptions` setting `foreign_keys=ON`, `journal_mode=WAL`, `synchronous=NORMAL` and a 5s busy timeout. These are **per-connection** pragmas, so they are configured through connect options rather than executed as a one-off query.

See [dashboard/README.md](README.md#configuration) for the full list of runtime environment variables.

## Authorization

Two independent mechanisms; see [dashboard/README.md](README.md#security-model) for the operator-facing description.

- **Browsing** is gated by GitHub OAuth when `GITHUB_CLIENT_ID`/`GITHUB_CLIENT_SECRET` are set. Setting `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` closes anonymous reads (requiring login for UI/API reads, an API key for writes & `/mcp`, and an API key or session for `hotspots.md`), and **fails closed (`503`/`401`)** if OAuth is not configured. When `OMNIVORE_GITHUB_ORG` or `OMNIVORE_ALLOWED_USERS` is set, interactive logins, view sessions, source reads, and project writes are scoped to active org members / allowlisted users / dashboard admins.
- **Project mutations** (`/projects/{id}/settings`, thresholds, tags, ratchet, webhooks, delete, API keys) go through `require_project_write_middleware`: dashboard admin, or admin/maintain/write on the project's linked repo (plus viewer-policy scoping). A project with no linked repo is admin-only.
- **Global settings, global webhooks, and global API keys** require `is_dashboard_admin`, resolved from `OMNIVORE_ADMIN_USERS` then `OMNIVORE_GITHUB_ORG`.
- **Write APIs & `/mcp`** authenticate via `X-API-Key` or `Authorization: Bearer <key>`. Enabling OAuth or `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` immediately fails closed (`401`) on write APIs even with zero keys. Project-scoped keys are restricted to their target project for both ingest and `/mcp` tools.
- **The source fragment** (`/api/v1/source/...`) requires a session + viewer/repo authorization when OAuth is on (unlinked projects with embedded source require dashboard admin when no org/allowlist is configured), and only falls back to the server's `GITHUB_TOKEN` when OAuth is off. `GET /api/v1/coverage/{project_id}/latest` always strips embedded `sourceContent` from `files_json`.

**Tables:**
- `projects` — project metadata, thresholds, patch threshold, ratchet settings
- `coverage_snapshots` — per-series `(target, source)` snapshots with `files_json` blob
- `series_ratchets` — per-series auto-advancing line/branch coverage floors
- `pr_patch_coverage` — persisted PR diff/patch coverage & uncovered changed lines (30-day retention)
- `webhooks` — Slack, Discord, and generic JSON webhook endpoints (secrets encrypted via `OMNIVORE_SECRET_KEY`)
- `source_cache` — cached GitHub source files keyed by `(repo, path, commit_ref)`
- `settings` — singleton global defaults and retention settings
- `api_keys` — SHA-256 hashed global or project-scoped API keys
- `sessions` — server-side GitHub OAuth sessions (tokens encrypted via `OMNIVORE_SECRET_KEY`)
- `permission_cache` — 5-minute TTL cache of GitHub repo permissions and active org membership (`org-v2:{org}`)

## Parsers (Multi-Format Ingestion)

All parsers normalize to `(OmnivoreReport, CoverageSnapshot)` — a common model that feeds into the same storage and display pipeline.

| Parser | Module | Input Format | Use Case |
|---|---|---|---|
| Kover / JaCoCo XML | `parsers::jacoco_xml` | Kover `koverXmlReport` / JaCoCo `report.xml` | Kotlin, Android, JVM |
| Cobertura XML | `parsers::cobertura_xml` | Cobertura `coverage.xml` | Python, .NET, JS/TS, Ruby, PHP |
| llvm-cov | `parsers::llvm_cov` | `llvm-cov export -format=text` (JSON) | Rust (`cargo llvm-cov --json`), Swift/Xcode, C/C++ |
| Go coverprofile | `parsers::go_coverprofile` | `go test -coverprofile` | Go (native format, no conversion) |
| Python coverage.py | `parsers::python_coverage` | `coverage json` | Python (native format, no conversion) |
| lcov | `parsers::lcov` | lcov trace files | C/C++ (gcov/lcov), JS/TS (c8/nyc/Vitest) |
| Omnivore JSON | `parsers::omnivore_json` | Omnivore native JSON schema | Custom tooling and fixtures |

**Line numbers are bounded at ingest.** `CoverageSnapshot::from_report` takes
`&mut OmnivoreReport` and drops records outside `1..=MAX_LINE_NUMBER`
(2,000,000) before serializing `files_json`. Go coverprofile additionally
rejects implausible block ranges, because it is the only format where one
record expands into many lines.

**Target vs. source:** `target` is the execution environment (`JVM_UNIT`, `ANDROID_INSTRUMENTED`, …); `source` is the tool that produced the data (`kover`, `jacoco`, `cobertura`, `llvm-cov`, `lcov`, `go`, `python-coverage`, `omnivore-agent`). Trends and retention are keyed on `(target, source)` so two tools measuring the same target render as independent series.

Format auto-detection strips leading UTF-8 BOMs and inspects JSON root keys (`"format":"omnivore"`, `"type":"llvm.coverage"`, `"executed_lines"` + `"num_statements"`), line prefixes (`TN:`/`SF:` for lcov, `mode:` for Go coverprofile), and XML tags (`<coverage` for Cobertura, `<report` for JaCoCo/Kover). XML parsers strip declarations and DOCTYPEs before parsing (no DTD/entity resolution).

## Frontend

HTMX + Askama 0.16 templates with Chart.js for trend graphs — all JS assets are self-hosted under `crates/omnivore-server/static/` (`theme-init.js`, `app.js`, `projects.js`, `project_detail.js`, `file_coverage.js`, plus vendored `vendor/htmx.min.js` and `vendor/chart.umd.min.js`) with zero external CDN requests and zero inline scripts or `on*=` event handlers.

**Pages:**
| Path | Template | Description |
|---|---|---|
| `/` | `projects.html` | Project list with sparklines, pinning, tags, activity log |
| `/projects/{id}` | `project_detail.html` | Stats, trend chart, hotspots, file tree, activity log |
| `/projects/{id}/files/{path}` | `file_coverage.html` | Source code with line-level coverage gutter marks |
| `/projects/{id}/settings` | `project_settings.html` | GitHub repo, source root, thresholds, ratchet, tags, API keys, webhooks |
| `/settings` | `settings.html` | Global thresholds, retention policy, API keys, webhooks, system health link |
| `/health` | `health.html` | System health: uptime, DB size, snapshot count, last ingest |
| `/badge/{project_id}` | (SVG) | Shields.io-style coverage badge |
| `/embed/{project_id}/trend` | (SVG) | Embeddable trend chart (params: limit, metric, target, source, width, height, theme) |

**Static asset resolution:** `resolve_static_dir()` checks `OMNIVORE_STATIC_DIR`, `<executable_dir>/static`, `./static`, and `CARGO_MANIFEST_DIR/static` so both release tarballs and Docker images serve `/static/*` without extra flags.

**Escaping invariants:**
- Use `routes::pages::html_escape` for manually constructed HTML text and attributes (escapes `'`, `&`, `<`, `>`, `"`).
- Use `routes::pages::json_for_script` for JSON data blocks embedded in `<script type="application/json" id="trend-data">` (`all_trends_json`), escaping `<`, `>`, and `&` so attacker-controlled strings cannot break out of the data element.
- `routes::embed` and `routes::badge` XML-escape text and strip XML 1.0 illegal control/noncharacter code points in `image/svg+xml` responses.
- A strict CSP (`script-src 'self'`, zero `'unsafe-inline'`) and `X-Content-Type-Options: nosniff` are set globally in `build_router`.
