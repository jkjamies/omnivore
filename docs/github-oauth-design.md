# GitHub OAuth & Role-Based Access

## Overview

GitHub OAuth App provides authentication and role-based access control for the Omnivore dashboard. Users sign in with their GitHub account. Project-level permissions are derived from the user's GitHub repo permissions — no separate role management needed.

A future migration to GitHub App is straightforward if we need webhooks, bot identity, or fine-grained installation tokens. The OAuth login flow is nearly identical; the session/permission/role logic stays unchanged.

## Backwards Compatibility

If `GITHUB_CLIENT_ID` and `GITHUB_CLIENT_SECRET` are not configured, the dashboard remains open (no login required) **unless** `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` is set, in which case the server fails closed (`503 Service Unavailable` on UI/read/settings routes and `401 Unauthorized` on machine endpoints, `/mcp`, and `hotspots.md`).

## Authentication Flow

1. User clicks "Sign in with GitHub" on the dashboard
2. Redirected to GitHub OAuth authorization page (`https://github.com/login/oauth/authorize`)
3. GitHub redirects back to `/auth/callback` with an authorization code
4. Dashboard exchanges the code for an access token via `POST https://github.com/login/oauth/access_token`
5. Dashboard fetches user profile via `GET https://api.github.com/user`
6. Creates a server-side session in SQLite, sets `HttpOnly` / `SameSite=Lax` / `Secure` session cookie
7. Subsequent requests use the session; GitHub token is used for API calls on behalf of the user

### OAuth Scopes

Configured via `OMNIVORE_GITHUB_SCOPES`; default `read:user,read:org`.

- `read:user` — user profile (username, avatar)
- `read:org` — org membership check (only if `OMNIVORE_GITHUB_ORG` is set)
- `repo` — **not requested by default.** Needed only for permission checks and
  source fetching on *private* repositories. It grants full read **and write**
  on every private repo the user can reach, and the token is stored server-side
  for the life of the session, so it is opt-in:
  `OMNIVORE_GITHUB_SCOPES=read:user,read:org,repo`.

The login flow includes a `state` parameter, stored in a 10-minute single-use `HttpOnly`
cookie (cleared immediately on mismatch or completion) and verified in constant time at
the callback before the code is exchanged. Without it, an attacker can hand a victim's
browser their own authorization code and silently log the victim into the attacker's account.

## Session Storage

Server-side sessions stored in a `sessions` SQLite table:

```sql
sessions (
    id TEXT PRIMARY KEY,          -- random session token (cookie value)
    github_username TEXT NOT NULL,
    github_token TEXT NOT NULL,   -- user's OAuth access token
    avatar_url TEXT,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL       -- default: 7 days from creation
)
```

- Session ID is a cryptographically random token (not a JWT)
- Cookie: 7-day `Max-Age`, `HttpOnly`, `SameSite=Lax`, and `Secure` (along with
  `Strict-Transport-Security` HSTS) when `OMNIVORE_DASHBOARD_URL` is `https://`
  or `OMNIVORE_COOKIE_SECURE=true`. `Secure` cannot simply be hardcoded on: the
  cookie would never be sent over plain HTTP, breaking login for
  `http://localhost:3000`.
- Expired sessions pruned on each login or periodically

> `github_token` is encrypted (ChaCha20-Poly1305) when `OMNIVORE_SECRET_KEY` is
> set. **Without it the token is stored in plaintext**, so `omnivore.db` is a
> credential store: read access to the file (a backup, a stray volume mount)
> yields working GitHub tokens for every logged-in user. That is the main reason
> the default scope set excludes `repo`, and why any deployment with OAuth on
> should set the key. Plaintext and encrypted rows coexist, so enabling it on an
> existing instance logs nobody out.

## Project-Level Permissions

Permissions are derived from the user's access to the project's linked `github_repo`. Checked via `GET /repos/{owner}/{repo}/collaborators/{username}/permission`.

| GitHub Repo Permission | View Project & Trends | Settings / Keys / Delete | Export | File Source Code |
|---|---|---|---|---|
| `admin` / `maintain` / `write` | Yes | Yes | Yes | Yes |
| `read` | Yes | No | Yes | Yes |
| `none` / no access | Yes | No | Yes | No |
| Not logged in | Yes* | No | Yes* | No |

\*When `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`, unauthenticated visitors cannot browse coverage, query read APIs, or export reports; browser GET navigations (`Accept: text/html`, non-HTMX) receive `303 See Other` to `/auth/login`, while API/HTMX/non-GET requests receive `401 Unauthorized`.

Enforced by `require_project_write_middleware` on every mutating project route.
A project with **no** linked `github_repo` has nothing to check against, so it
is dashboard-admin only.

The source-code view (`/api/v1/source/{project_id}/files/{*file_path}`, served
with `Cache-Control: no-store, private`) requires a session whenever OAuth is
enabled and verifies repository read permission (or dashboard admin) **before**
serving embedded `source_content`, shared `source_cache` entries (isolated per
`source_root`), or fetching from GitHub.

### Key Design Decisions

- **Coverage data is visible by default, and lockable with one flag.** By default, users without repo access can see coverage stats, trends, and hotspots while settings, webhooks, keys, and source code stay protected. Because file paths can reveal internal codebase structure, set `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` whenever read access should require login.
- **Source code access is gated by the user's own token, not the server's.** The logged-in user's OAuth token fetches from GitHub, so GitHub itself enforces access — no extra logic needed. The server's `GITHUB_TOKEN` is used as a fallback **only** when OAuth is disabled entirely. Falling back to it for anonymous visitors on an OAuth-enabled instance would defeat the whole mechanism: the fetched source is cached in `source_cache` and served to whoever asks next.
- **No `github_repo` linked = admin-managed project.** Projects without a linked GitHub repo are visible to viewers (subject to `OMNIVORE_REQUIRE_LOGIN_TO_VIEW`), and only dashboard admins can manage their settings.

### Permission Caching

Repo permission checks are cached in SQLite to avoid excessive GitHub API calls:

```sql
permission_cache (
    user_id TEXT NOT NULL,
    repo TEXT NOT NULL,
    permission TEXT NOT NULL,      -- admin, maintain, write, read, none
    expires_at TEXT NOT NULL,       -- 5 minute TTL
    PRIMARY KEY (user_id, repo)
)
```

On each permission check: if cache exists and not expired, use it. Otherwise fetch from GitHub API and upsert definitive responses (`200`, `403`, `404`); transient GitHub `5xx`, `429`, or network errors deny access without poisoning the 5-minute cache. Expired rows are pruned periodically.

## Dashboard Admin Access

Dashboard-level admin controls (global settings, global API keys, global webhooks) require an
explicit grant.

**Resolution order:**

1. **`OMNIVORE_ADMIN_USERS`** — comma-separated GitHub usernames. Unambiguous,
   and the recommended setting for a self-hosted instance.
2. **`OMNIVORE_GITHUB_ORG`** — GitHub org owners = dashboard admin.
3. **Neither set** — nobody is a dashboard admin. Project-level management still
   works via repo permissions; only the global controls are unreachable.

| Scenario | How admin is determined |
|---|---|
| Solo dev | `OMNIVORE_ADMIN_USERS=yourname` |
| Small startup (no org) | `OMNIVORE_ADMIN_USERS=lead1,lead2`; devs manage their own projects via repo permissions |
| Organization | `OMNIVORE_GITHUB_ORG=acme` → org owners are admins |

> **Removed:** an earlier design auto-granted dashboard admin to anyone with
> `admin`/`maintain` on *any* linked repo. Because ingest auto-creates projects
> and the project write API sets `github_repo`, that let an outsider upload a
> report, link a repository they own, and promote themselves to dashboard admin.
> Zero-configuration admin resolution is not safe when project-to-repo links are
> themselves claimable.

**What admins can do:**
- Manage global settings (thresholds, retention)
- Create and delete global API keys and global webhooks
- Access all project settings (regardless of repo permission)

**What viewers can do:**
- View all projects, trends, hotspots
- Access project settings/exports/source only where their repo permissions allow

## API Endpoint Access

| Endpoint | Auth |
|---|---|
| `POST /api/v1/ingest/coverage` | API key (`X-API-Key` or `Authorization: Bearer`); fails closed (`401`) whenever OAuth is enabled, `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`, `OMNIVORE_REQUIRE_API_KEY=true`, or any API keys exist |
| `POST /api/v1/projects`, `PATCH /api/v1/projects/{id}` | API key (same fail-closed rule as ingest; project-scoped keys are restricted to their project and cannot change `github_repo`) |
| `GET/POST /api/v1/webhooks`, `DELETE /api/v1/webhooks/{id}` | API key (same fail-closed rule as ingest; project-scoped keys restricted to their project) |
| `POST /mcp` | API key (`Authorization: Bearer` or `X-API-Key`; closes when keys exist, `OMNIVORE_REQUIRE_API_KEY=true`, or `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`) |
| `GET /api/v1/projects/{id}/hotspots.md` | API key or browser OAuth session whenever keys exist, `OMNIVORE_REQUIRE_API_KEY=true`, or `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` |
| `GET /api/v1/source/{project_id}/files/{*file_path}` | OAuth session + GitHub repo read permission (or admin) when OAuth is enabled; `Cache-Control: no-store, private` |
| `GET /api/v1/coverage/*`, `GET /api/v1/projects`, `/badge/*`, `/embed/*`, `/projects/{id}/export/report` | Open by default, or OAuth session when `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` |
| `GET /api/v1/health`, `GET /health` | Always reachable (for load balancers and container healthchecks) |
| Web UI pages | OAuth session (mutating/settings routes always; read routes when `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`) |

## Per-User Benefits

Once users have individual sessions:

- **Source fetching uses the user's token** instead of a shared server `GITHUB_TOKEN` — no shared privileged token
- **Project permissions are derived directly from GitHub** without maintaining a parallel ACL database
- **Configurable retention, global API keys, and global webhooks** are restricted to dashboard admins

## Auth Routes

| Method | Path | Description |
|---|---|---|
| `GET` | `/auth/login` | Redirect to GitHub OAuth authorization |
| `GET` | `/auth/callback` | Handle OAuth callback, create session |
| `POST` | `/auth/logout` | Destroy session, clear cookies (CSRF-protected when OAuth is enabled) |
| `GET` | `/auth/me` | Current user info (for UI display) |

## Environment Variables

| Variable | Required | Description |
|---|---|---|
| `GITHUB_CLIENT_ID` | No | GitHub OAuth App client ID (enables OAuth login) |
| `GITHUB_CLIENT_SECRET` | No | GitHub OAuth App client secret |
| `OMNIVORE_GITHUB_SCOPES` | No | OAuth scopes requested at login (default: `read:user,read:org`; add `repo` only for private-repo source viewing) |
| `OMNIVORE_ADMIN_USERS` | No | Comma-separated GitHub usernames granted dashboard admin |
| `OMNIVORE_GITHUB_ORG` | No | GitHub organization slug; if set, org owners = dashboard admin |
| `OMNIVORE_REQUIRE_LOGIN_TO_VIEW` | No | When `true`, require login to browse coverage, an API key for writes & `/mcp`, and an API key or browser session for `hotspots.md` (fails closed if OAuth is unset) |
| `OMNIVORE_COOKIE_SECURE` | No | Force `Secure` cookies and HSTS (auto-enabled when `OMNIVORE_DASHBOARD_URL` starts with `https://`) |
| `OMNIVORE_DASHBOARD_URL` | No | Public dashboard URL for links, HSTS/cookie defaults, and `/mcp` `Origin` checks |
| `OMNIVORE_SECRET_KEY` | No | ChaCha20-Poly1305 encryption key for session tokens and webhook secrets at rest, plus CSRF signing |
| `OMNIVORE_SECRET_KEY_PREVIOUS` | No | Comma-separated fallback keys tried when decrypting existing rows during key rotation |
| `GITHUB_TOKEN` | No | Fallback token for PR comments from CI (and source fetching in open mode) |

## Future: GitHub App Migration

If we later need webhooks (push-triggered coverage checks), bot identity (PR comments from "Omnivore" instead of a user), or fine-grained installation tokens, we can migrate to a GitHub App. The migration is small:

1. Register a GitHub App on github.com (setup, not code)
2. Update token exchange endpoint + add refresh token logic (~20 lines)
3. Add webhook endpoint (new route, only if we want push events)
4. Add installation token caching (only if we want bot actions)

Session logic, permission checks, roles, and UI remain unchanged.
