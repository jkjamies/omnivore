# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in Omnivore, please **do not** open a public GitHub issue. Instead, report it privately using [GitHub Security Advisories](https://github.com/jkjamies/omnivore/security/advisories/new) on `jkjamies/omnivore`.

Please include:
- A clear description of the issue and its impact
- Steps to reproduce (minimal HTTP request, configuration, or test case)
- Affected version or commit SHA

## Security Posture & Operator Guidance

Omnivore is designed to start with zero configuration on `localhost`, so both access controls default to open until configured — once GitHub OAuth or `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` is enabled, write APIs fail closed (`401`) even before any API key is created (and `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` without OAuth fails closed with `503`/`401`). Before exposing an instance beyond localhost, review [dashboard/README.md](dashboard/README.md#security-model) and apply the hardening checklist:

- **`OMNIVORE_REQUIRE_API_KEY=true`** — enforce `X-API-Key` / `Authorization: Bearer` on all write endpoints and `/mcp`, even before keys exist or if the last key is deleted.
- **`OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`** — require GitHub OAuth login for UI/API reads, an API key for writes & `/mcp`, and an API key or browser session for `hotspots.md`.
- **`OMNIVORE_ALLOW_PROJECT_AUTOCREATE=false`** — prevent unapproved callers from creating new projects on ingest.
- **`OMNIVORE_SECRET_KEY=<32+ char secret>`** — encrypt GitHub OAuth session tokens and webhook HMAC secrets at rest (ChaCha20-Poly1305, fail-closed) and persist CSRF signing keys across restarts. Use **`OMNIVORE_SECRET_KEY_PREVIOUS`** (comma-separated) during zero-downtime key rotation.
- **`OMNIVORE_ADMIN_USERS` / `OMNIVORE_GITHUB_ORG` / `OMNIVORE_ALLOWED_USERS`** — explicitly designate dashboard administrators (required for global settings and changing a project's linked `github_repo` when OAuth is enabled) and restrict interactive OAuth logins to active org members or allowlisted users.
- **`OMNIVORE_DASHBOARD_URL=https://...`** — emit `Secure` session cookies (`__Host-` OAuth state cookie), enable `Strict-Transport-Security` (HSTS), and restrict `/mcp` browser `Origin` checks.
- **`OMNIVORE_TRUST_PROXY=true`** — enable *only* behind a trusted reverse proxy so rate limiting uses the rightmost valid `X-Forwarded-For` IP (ignored by default).

## Built-in Protections

- **SSRF guard & cap on webhooks:** Webhook registrations are always capped at 20 per scope (global or per-project). Outbound deliveries require `https://`, enforce a 3-second DNS lookup timeout, disable redirects, and validate resolved IPs against loopback, private RFC 1918, link-local, CGNAT, reserved, and IPv4-mapped IPv6 ranges at connect time via a custom DNS resolver (private/LAN URLs are blocked unless `OMNIVORE_ALLOW_PRIVATE_WEBHOOKS=true`).
- **MCP DNS-rebinding & isolated rate limiting:** `POST /mcp` rejects cross-origin browser requests unless the `Origin` matches `OMNIVORE_CORS_ORIGINS`, `OMNIVORE_DASHBOARD_URL`, or explicit loopback on both `Origin` and `Host`, enforces a 64 KiB body cap after origin, pre-auth rate-limit, and auth checks, and charges batch items against per-subsystem isolated rate limiters (`Ingest`, `Mcp`, `Hotspots`, `WebhookTest`, `Auth`).
- **XML, tree & parser bounds:** XML parsers strip declarations and DOCTYPEs (no external entity resolution); ingest enforces `OMNIVORE_MAX_UPLOAD_BYTES`, bounds line numbers to `1..=2_000_000`, drops embedded `source_content > 2 MiB`, clamps rendered source rows at 50,000, and builds/renders file trees iteratively with depth capped at 64.
- **Zero CDN runtime dependencies & strict CSP:** All frontend JavaScript (`theme-init.js`, `app.js`, `projects.js`, `project_detail.js`, `file_coverage.js`, and vendored `htmx.min.js` / `chart.umd.min.js`) is self-hosted under `/static/` with strict `script-src 'self'` CSP (zero inline scripts or `on*=` handlers), `X-Frame-Options: DENY` (omitted only on sandboxed `/embed/*` iframes), `Permissions-Policy`, and `Cross-Origin-Opener-Policy`.
