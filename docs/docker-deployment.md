# Docker Deployment

The Omnivore Dashboard is a single Rust binary with an embedded SQLite database — ideal for lightweight, always-on Docker deployments.

## Quick Start

Pull the pre-built multi-arch image (`linux/amd64`, `linux/arm64`) from GitHub Container Registry:

```sh
docker run -d \
  --name omnivore \
  -p 127.0.0.1:3000:3000 \
  -v omnivore-data:/data \
  ghcr.io/jkjamies/omnivore:latest
```

Or run via the root [docker-compose.yml](../docker-compose.yml) (which binds `127.0.0.1:3000` by default; set `OMNIVORE_BIND_IP=0.0.0.0` only after enabling auth):

```sh
docker compose up -d
```

To build from source instead:

```sh
cd dashboard
docker build -t omnivore-dashboard .
docker run -d \
  --name omnivore \
  -p 127.0.0.1:3000:3000 \
  -v omnivore-data:/data \
  omnivore-dashboard
```

The dashboard is now running at `http://localhost:3000` (and the read-only MCP endpoint at `http://localhost:3000/mcp`). The image includes a built-in `HEALTHCHECK` powered by `omnivore-dashboard healthcheck`.

## Configuration

All configuration is via environment variables:

| Variable | Default | Description |
|---|---|---|
| `DATABASE_URL` | `sqlite:/data/omnivore.db?mode=rwc` | SQLite database path |
| `BIND_ADDR` | `0.0.0.0:3000` | Listen address and port |
| `RUST_LOG` | `info` | Log level (`debug`, `info`, `warn`, `error`) |
| `GITHUB_TOKEN` | *(none)* | GitHub token for PR comments and source fetching |
| `OMNIVORE_DASHBOARD_URL` | *(none)* | Public URL for PR comment & webhook links (e.g., `https://omnivore.example.com`) |
| `GITHUB_CLIENT_ID` | *(none)* | GitHub OAuth App client ID (enables login) |
| `GITHUB_CLIENT_SECRET` | *(none)* | GitHub OAuth App client secret |
| `OMNIVORE_STATIC_DIR` | `/opt/omnivore/static` | Path to static assets directory (auto-detected outside Docker; set explicitly in the image) |
| `OMNIVORE_ADMIN_USERS` | *(none)* | Comma-separated GitHub usernames granted dashboard admin |
| `OMNIVORE_ALLOWED_USERS` | *(none)* | Comma-separated GitHub usernames allowed interactive OAuth access (restricts logins alongside `OMNIVORE_GITHUB_ORG` and `OMNIVORE_ADMIN_USERS`) |
| `OMNIVORE_GITHUB_ORG` | *(none)* | GitHub org for admin resolution (org owners = dashboard admins) and viewer restriction (only active org members may log in) |
| `OMNIVORE_GITHUB_SCOPES` | `read:user,read:org` | OAuth scopes. Add `repo` only for private-repo source viewing |
| `OMNIVORE_COOKIE_SECURE` | *(auto)* | Force `Secure` on auth cookies and enable HSTS; defaults to on when `OMNIVORE_DASHBOARD_URL` is `https://` |
| `OMNIVORE_REQUIRE_API_KEY` | `false` | Require `X-API-Key` or `Authorization: Bearer` on all writes and `/mcp`, even before any key exists |
| `OMNIVORE_CORS_ORIGINS` | *(same-origin)* | Comma-separated allowed origins, or `*` (also checked by `/mcp` `Origin` validation) |
| `OMNIVORE_MAX_UPLOAD_BYTES` | `33554432` | Maximum ingest body size (server default: 32 MiB; CLI `upload` default: 128 MiB) |
| `OMNIVORE_RATCHET_BRANCHES` | `main,master` | Branches whose snapshots may raise a ratchet floor |
| `OMNIVORE_RATCHET_REQUIRE_BRANCH` | `false` | When `true`, uploads with no branch never raise a ratchet floor |
| `OMNIVORE_SECRET_KEY` | *(none)* | Encrypts stored GitHub session tokens and webhook secrets at rest and signs CSRF / OAuth state cookies (use a high-entropy key such as `openssl rand -hex 32`) |
| `OMNIVORE_SECRET_KEY_PREVIOUS` | *(none)* | Comma-separated previous `OMNIVORE_SECRET_KEY` values tried during decryption and CSRF / OAuth state verification for zero-downtime key rotation |
| `OMNIVORE_REQUIRE_LOGIN_TO_VIEW` | `false` | Require login to browse coverage, an API key for writes & `/mcp`, and an API key or session for `hotspots.md` (fails closed `503`/`401` if OAuth is unset) |
| `OMNIVORE_ALLOW_PROJECT_AUTOCREATE` | `true` | Let ingest create a project it has not seen before |
| `OMNIVORE_ALLOW_PRIVATE_WEBHOOKS` | `false` | Allow private/LAN HTTP webhook URLs (blocked by default as an SSRF guard) |
| `OMNIVORE_INGEST_RATE_LIMIT` | `60` | Requests per minute per client for ingest (`0` disables ingest throttling only; non-zero values also serve as fallback for `/mcp`). Webhook tests and `/auth/*` use a fixed `30`/min cap |
| `OMNIVORE_MCP_RATE_LIMIT` | `60` | Requests per minute per client for `/mcp` (counted per batch item; falls back to non-zero `OMNIVORE_INGEST_RATE_LIMIT` if unset) |
| `OMNIVORE_HOTSPOTS_RATE_LIMIT` | `60` | Requests per minute per client for `hotspots.md` (`0` disables) |
| `OMNIVORE_TRUST_PROXY` | `false` | Honor the rightmost valid IP in `X-Forwarded-For` behind a trusted reverse proxy (ignored by default) |
| `OMNIVORE_DB_MAX_CONNECTIONS` | `8` | Maximum SQLite pool connections for file-backed DBs (clamped `2`–`32`) |

Snapshot retention limits (default: 30 full / 60 summary per `(project, target, source)` series) are configured via the `/settings` UI and persisted in SQLite.

### Before exposing this beyond localhost

With zero configuration, the dashboard starts open on both axes so a local trial works immediately. Enabling GitHub OAuth or `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` immediately closes all write APIs (`401`) even before any API key is created; setting `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` without OAuth fails closed (`503`/`401`). At minimum for an exposed instance:

```sh
-e OMNIVORE_REQUIRE_API_KEY=true \
-e OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true \
-e GITHUB_CLIENT_ID=... -e GITHUB_CLIENT_SECRET=... \
-e OMNIVORE_ADMIN_USERS=yourname \
-e OMNIVORE_GITHUB_ORG=your-org \
-e OMNIVORE_SECRET_KEY=... \
-e OMNIVORE_DASHBOARD_URL=https://omnivore.example.com
# Or use -e OMNIVORE_ALLOWED_USERS=alice,bob instead of OMNIVORE_GITHUB_ORG
# Add -e OMNIVORE_TRUST_PROXY=true only when behind a trusted reverse proxy
```

Generate `OMNIVORE_SECRET_KEY` once (e.g. `openssl rand -base64 32`) and keep it
somewhere durable — not inline in the run command, which would make a new one
each time. It encrypts the GitHub tokens and webhook signing secrets stored in
SQLite (and signs CSRF and OAuth state cookies across restarts), so without it
`omnivore.db` holds those secrets in plaintext. Enabling it later is safe
(existing sessions keep working, new ones are encrypted). To rotate keys without
downtime, move the old key(s) into `OMNIVORE_SECRET_KEY_PREVIOUS`
(comma-separated) while deploying the new `OMNIVORE_SECRET_KEY` — dropping the
old key without listing it in `OMNIVORE_SECRET_KEY_PREVIOUS` logs everyone out
and invalidates encrypted webhook secrets.

Note that by default coverage numbers and file paths stay readable even with
OAuth on — set `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` (or put an authenticating
reverse proxy in front) to require authentication for browsing and `/mcp`. See
[dashboard/README.md](../dashboard/README.md#security-model).

The server runs as an unprivileged user (uid 10001) and writes only to
`/data`. See [Data Persistence](#data-persistence) for how ownership of bind
mounts is handled.

Pass env vars with `-e`:

```sh
docker run -d \
  --name omnivore \
  -p 127.0.0.1:3000:3000 \
  -v omnivore-data:/data \
  -e GITHUB_TOKEN=ghp_xxx \
  -e OMNIVORE_DASHBOARD_URL=https://omnivore.example.com \
  ghcr.io/jkjamies/omnivore:latest
```

Or use an env file:

```sh
# omnivore.env
GITHUB_TOKEN=ghp_xxx
OMNIVORE_DASHBOARD_URL=https://omnivore.example.com

docker run -d \
  --name omnivore \
  -p 127.0.0.1:3000:3000 \
  -v omnivore-data:/data \
  --env-file omnivore.env \
  ghcr.io/jkjamies/omnivore:latest
```

## Data Persistence

The SQLite database lives at `/data/omnivore.db` inside the container. **Always mount a volume** to `/data` so data survives container restarts:

```sh
# Named volume (Docker manages the location)
-v omnivore-data:/data

# Bind mount (you choose the host path)
-v /path/on/host:/data
```

The server runs as a non-root user, **UID 10001**. On startup `docker-entrypoint.sh` re-owns non-symlink files in `/data` (`! -type l`, `chown -h`) that UID 10001 doesn't own, then drops root with `setpriv --no-new-privs` before starting the server, so bind mounts and volumes created by older root-run images work without a manual `chown`.

If you start the container with `--user`, that step is skipped and the mounted directory must already be writable by the user you chose.

## Docker Compose

Matches the root [`docker-compose.yml`](../docker-compose.yml):

```yaml
services:
  omnivore:
    image: ghcr.io/jkjamies/omnivore:latest
    # To build from source instead, comment `image:` and uncomment `build:`:
    # build: ./dashboard
    container_name: omnivore
    ports:
      # Set OMNIVORE_BIND_IP=0.0.0.0 (with auth enabled) to expose beyond localhost.
      - "${OMNIVORE_BIND_IP:-127.0.0.1}:${OMNIVORE_PORT:-3000}:3000"
    volumes:
      - omnivore-data:/data
    environment:
      - DATABASE_URL=sqlite:/data/omnivore.db?mode=rwc
      - BIND_ADDR=0.0.0.0:3000
      - RUST_LOG=info
      # - OMNIVORE_TRUST_PROXY=true  # enable only behind a trusted reverse proxy
    stop_grace_period: 15s
    security_opt:
      - no-new-privileges:true
    restart: unless-stopped

volumes:
  omnivore-data:
```

## QNAP NAS Deployment

The dashboard runs comfortably on QNAP NAS devices via Container Station. The Rust binary is small, SQLite needs minimal RAM, and coverage uploads are infrequent.

### Option 1: Container Station UI

1. Copy the `dashboard/` directory to your QNAP (or clone the repo)
2. Open **Container Station** > **Create** > **Docker Compose**
3. Point to the `docker-compose.yml` or paste the compose config above
4. Set a shared folder as the data volume (e.g., `/share/Container/omnivore:/data`)
5. Click **Create**

### Option 2: SSH + Docker CLI

```sh
ssh admin@<qnap-ip>

# Pull the pre-built multi-arch image (or build from ./dashboard)
docker pull ghcr.io/jkjamies/omnivore:latest

# Run bound to localhost (put QNAP Reverse Proxy / TLS in front, or bind -p 3000:3000 after enabling auth)
docker run -d \
  --name omnivore \
  -p 127.0.0.1:3000:3000 \
  -v /share/Container/omnivore-data:/data \
  --restart unless-stopped \
  ghcr.io/jkjamies/omnivore:latest
```

### Pointing CI / Test Rigs at the NAS

Terminate TLS in front of the NAS (e.g. QNAP Reverse Proxy, Caddy, or Nginx with `OMNIVORE_TRUST_PROXY=true` on the container) before sending credentials: `omnivore-dashboard upload` and the GitHub Action **refuse to transmit `X-API-Key` or `X-GitHub-Token` over plaintext HTTP off-loopback**.

```sh
# Built-in CLI uploader (enforces HTTPS off-loopback, retries transient errors,
# and reads OMNIVORE_API_KEY from the environment rather than process argv)
export OMNIVORE_API_KEY="..."
omnivore-dashboard upload \
  --server https://omnivore.example.com \
  --project my-project \
  --format kover \
  --file build/reports/kover/report.xml

# GitHub Actions repository variable
# Settings > Secrets and variables > Actions > Variables:
#   OMNIVORE_DASHBOARD_URL=https://omnivore.example.com
```

### Resource Requirements

| Resource | Requirement |
|---|---|
| CPU | Minimal — idle most of the time |
| RAM | ~20-30 MB resident |
| Disk | Binary ~10 MB + DB grows with snapshots |
| Network | Port 3000 (configurable via `BIND_ADDR`) |

## Updating

With pre-built GHCR images (recommended):

```sh
docker compose pull && docker compose up -d
# or with docker run:
docker pull ghcr.io/jkjamies/omnivore:latest
docker stop omnivore && docker rm omnivore
docker run -d --name omnivore -p 127.0.0.1:3000:3000 -v omnivore-data:/data --restart unless-stopped ghcr.io/jkjamies/omnivore:latest
```

Or rebuilding from local source:

```sh
cd dashboard
docker build -t omnivore-dashboard .
docker stop omnivore && docker rm omnivore
docker run -d --name omnivore -p 127.0.0.1:3000:3000 -v omnivore-data:/data --restart unless-stopped omnivore-dashboard
```

## Troubleshooting

**Container exits immediately**: Check logs with `docker logs omnivore`. Common cause: volume mount permissions (when started with `--user`) or an invalid `DATABASE_URL`.

**HTTP 503 on all pages**: `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` is enabled without `GITHUB_CLIENT_ID` and `GITHUB_CLIENT_SECRET`. The server stays running and intentionally fails closed (`503 Service Unavailable` on UI/read routes, `401 Unauthorized` on machine APIs) until OAuth is configured.

**Database locked errors**: SQLite supports one writer at a time in WAL mode with a 5-second `busy_timeout`. The connection pool defaults to `8` connections for file-backed DBs and can be tuned between `2` and `32` via `OMNIVORE_DB_MAX_CONNECTIONS`.

**Can't reach from other machines**: Ensure you've enabled authentication (`OMNIVORE_REQUIRE_API_KEY=true`, GitHub OAuth, `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`), then bind port 3000 on `0.0.0.0` (e.g. `OMNIVORE_BIND_IP=0.0.0.0` in Compose or `-p 3000:3000` in `docker run`) and open port 3000 in your firewall/NAS security settings.
