# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in Omnivore, please **do not** open a public GitHub issue. Instead, report it privately using [GitHub Security Advisories](https://github.com/jkjamies/omnivore/security/advisories/new) on `jkjamies/omnivore`.

Please include:
- A clear description of the issue and its impact
- Steps to reproduce (minimal HTTP request, configuration, or test case)
- Affected version or commit SHA

## Security Posture & Operator Guidance

Omnivore is designed to start with zero configuration on `localhost`, so both access controls default to open until configured. Before exposing an instance beyond localhost, review [dashboard/README.md](dashboard/README.md#security-model) and apply the hardening checklist:

- **`OMNIVORE_REQUIRE_API_KEY=true`** — enforce `X-API-Key` / `Authorization: Bearer` on all write endpoints and `/mcp`, even before keys exist or if the last key is deleted.
- **`OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`** — require GitHub OAuth login for UI/API reads, an API key for `/mcp`, and an API key or browser session for `hotspots.md`.
- **`OMNIVORE_ALLOW_PROJECT_AUTOCREATE=false`** — prevent unapproved callers from creating new projects on ingest.
- **`OMNIVORE_SECRET_KEY=<32+ char secret>`** — encrypt GitHub OAuth session tokens and webhook HMAC secrets at rest (ChaCha20-Poly1305) and persist CSRF signing keys across restarts.
- **`OMNIVORE_ADMIN_USERS` / `OMNIVORE_GITHUB_ORG`** — explicitly designate dashboard administrators.
- **`OMNIVORE_DASHBOARD_URL=https://...`** — emit `Secure` session cookies and restrict `/mcp` browser `Origin` checks.

## Built-in Protections

- **SSRF guard on webhooks:** Outbound webhooks require `https://` and resolve + pin DNS targets against loopback, private RFC 1918, link-local, CGNAT, reserved, and IPv4-mapped IPv6 ranges (redirects disabled) unless `OMNIVORE_ALLOW_PRIVATE_WEBHOOKS=true`.
- **MCP DNS-rebinding protection:** `POST /mcp` rejects cross-origin browser requests unless the `Origin` matches `OMNIVORE_CORS_ORIGINS`, `OMNIVORE_DASHBOARD_URL`, or explicit loopback on both `Origin` and `Host`.
- **XML & parser bounds:** XML parsers strip declarations and DOCTYPEs (no external entity resolution); ingest enforces a configurable body limit (`OMNIVORE_MAX_UPLOAD_BYTES`) and bounds line numbers to `1..=2_000_000`.
- **Zero CDN runtime dependencies:** All frontend JavaScript (`htmx.min.js`, `chart.umd.min.js`) is self-hosted under `/static/vendor/` with a `script-src 'self'` CSP backstop.
