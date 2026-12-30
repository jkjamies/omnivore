# Omnivore Roadmap

See [features.md](features.md) for the complete list of implemented features.

## Recently Completed

- [x] **Cobertura XML parser** — 8th supported coverage format
- [x] **PR diff / patch coverage & commit status merge gates** — intersects PR diffs with executable lines and enforces patch thresholds & ratchets
- [x] **Read-only MCP server (`/mcp`)** — Streamable HTTP JSON-RPC endpoint exposing hotspots, uncovered line ranges, and PR patch gaps to coding agents
- [x] **Slack / Discord / generic webhooks** — signed outbound notifications on gate failures, ratchet violations, and coverage drops
- [x] **Unified single-binary CLI** — `omnivore-dashboard serve | upload | healthcheck`
- [x] **Multi-arch GHCR Docker packaging & release workflow** — `ghcr.io/jkjamies/omnivore` + `docker-compose.yml` + release tarballs

## Up Next

- [ ] **Color-coded tags** — user-selectable colors per tag
- [ ] **GitHub Checks API inline annotations** — mark uncovered lines directly in PR "Files changed"
- [ ] **GitLab MR & Bitbucket PR support** — expand PR comments/diff coverage beyond GitHub
- [ ] **Per-project retention policies** — override global snapshot retention per project
