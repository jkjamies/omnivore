# GitHub Actions Integration

## Basic Coverage Workflow (Kotlin / Gradle with Kover)

This workflow runs tests with [Kover](https://github.com/Kotlin/kotlinx-kover), generates a JaCoCo-compatible XML report, and uploads it to the Omnivore dashboard.

```yaml
name: Coverage

on:
  push:
    branches: [main]
  pull_request:
    branches: [main]

jobs:
  coverage:
    runs-on: ubuntu-latest
    permissions:
      contents: read
      pull-requests: write  # Required for PR comments
      statuses: write       # Required for commit status merge gates
    steps:
      - uses: actions/checkout@v4

      - uses: actions/setup-java@v4
        with:
          distribution: temurin
          java-version: '17'

      - uses: gradle/actions/setup-gradle@v4

      - name: Run tests and generate Kover XML
        run: ./gradlew koverXmlReport

      # Upload on main branch pushes (hardened raw curl example)
      - name: Upload coverage (main)
        if: github.ref == 'refs/heads/main'
        env:
          DASHBOARD_URL: ${{ vars.OMNIVORE_DASHBOARD_URL }}
          OMNIVORE_API_KEY: ${{ secrets.OMNIVORE_API_KEY }}
          PROJECT_ID: ${{ github.event.repository.name }}
          COMMIT_SHA: ${{ github.sha }}
          BRANCH: ${{ github.ref_name }}
        run: |
          # Reject newlines and normalize server URL; refuse to send API keys over plaintext HTTP.
          if [[ "$DASHBOARD_URL" == *$'\n'* || "$DASHBOARD_URL" == *$'\r'* ]]; then
            echo "::error::OMNIVORE_DASHBOARD_URL contains illegal newline characters"; exit 1
          fi
          DASHBOARD_URL="${DASHBOARD_URL#"${DASHBOARD_URL%%[![:blank:]]*}"}"
          DASHBOARD_URL="${DASHBOARD_URL%"${DASHBOARD_URL##*[![:blank:]]}"}"
          DASHBOARD_URL="${DASHBOARD_URL%%[?#]*}"
          while [[ "$DASHBOARD_URL" == */ ]]; do DASHBOARD_URL="${DASHBOARD_URL%/}"; done
          case "$DASHBOARD_URL" in
            https://*) ;;
            *) echo "::error::OMNIVORE_DASHBOARD_URL must use https://"; exit 1 ;;
          esac
          uri() { printf '%s' "$1" | jq -sRr @uri; }
          CURL_CFG=$(mktemp)
          chmod 600 "$CURL_CFG"
          trap 'rm -f "$CURL_CFG"' EXIT
          if [ -n "${OMNIVORE_API_KEY:-}" ]; then
            if [[ "$OMNIVORE_API_KEY" == *$'\n'* || "$OMNIVORE_API_KEY" == *$'\r'* ]]; then
              echo "::error::OMNIVORE_API_KEY contains illegal newline characters"; exit 1
            fi
            ESCAPED_KEY="${OMNIVORE_API_KEY//\\/\\\\}"
            ESCAPED_KEY="${ESCAPED_KEY//\"/\\\"}"
            printf 'header = "X-API-Key: %s"\n' "$ESCAPED_KEY" > "$CURL_CFG"
          fi
          URL="${DASHBOARD_URL}/api/v1/ingest/coverage?format=kover&project_id=$(uri "$PROJECT_ID")&project_name=$(uri "$PROJECT_ID")&commit_sha=$(uri "$COMMIT_SHA")&branch=$(uri "$BRANCH")"
          curl -sS -g --fail-with-body --max-redirs 0 --proto '=https' --config "$CURL_CFG" \
            -X POST -H "Content-Type: application/xml" \
            --data-binary @build/reports/kover/report.xml \
            -- "$URL"

      # Upload on PRs with comment (recommended: use the composite action)
      - name: Upload coverage (PR)
        if: github.event_name == 'pull_request'
        uses: jkjamies/omnivore/.github/actions/upload-coverage@main
        with:
          # Host hardcoded on purpose: this request carries GITHUB_TOKEN.
          server: https://omnivore.example.com
          project_id: ${{ github.event.repository.name }}
          format: kover
          api_key: ${{ secrets.OMNIVORE_API_KEY }}
          github_token: ${{ secrets.GITHUB_TOKEN }}
          fail_on_gate: true
          files: build/reports/kover/report.xml

      # Save report as artifact
      - name: Upload artifact
        if: always()
        uses: actions/upload-artifact@v4
        with:
          name: kover-coverage-report
          path: build/reports/kover/
```

## Using the Reusable GitHub Action

You can use the included composite action (`.github/actions/upload-coverage`) to upload one or more reports (including separate unit and instrumented targets) and optionally fail CI when coverage gates fail:

```yaml
- uses: jkjamies/omnivore/.github/actions/upload-coverage@main
  with:
    server: https://omnivore.example.com
    project_id: my-app
    format: jacoco
    api_key: ${{ secrets.OMNIVORE_API_KEY }}
    github_token: ${{ secrets.GITHUB_TOKEN }}
    fail_on_gate: true
    files: |
      app/build/reports/coverage/test/debug/report.xml:JVM_UNIT
      app/build/reports/coverage/androidTest/debug/connected/report.xml:ANDROID_INSTRUMENTED
```

Optional inputs: `project_name`, `format` (auto-detected if omitted), `api_key`, `github_token`, `base_branch` (defaults to the PR base branch or `main`), and `fail_on_gate` (default `false`). The action automatically detects `commit_sha`, `branch`, `github_repo`, `pr_number`, and `base_branch` from GitHub Actions context, enforces HTTPS off-loopback whenever `api_key` or `github_token` is supplied (using `--max-redirs 0` and mode-600 `curl --config` files so secrets never appear in `ps`), validates that 2xx responses are Omnivore JSON objects (so SSO/HTML 200 pages fail closed), and surfaces server `warnings` as GitHub `::warning::` annotations.

For non-GitHub CI providers (GitLab CI, Buildkite, CircleCI, Jenkins), use the built-in `omnivore-dashboard upload` CLI subcommand from the release binary or Docker image (`omnivore-dashboard upload --help`).

## Setup

### Repository Variables

Set these in **Settings > Secrets and variables > Actions > Variables**:

| Variable | Value |
|---|---|
| `OMNIVORE_DASHBOARD_URL` | Your dashboard URL (e.g., `https://omnivore.example.com`) |
| `OMNIVORE_DASHBOARD_HOST` | *(Optional)* Expected hostname used to pin `OMNIVORE_DASHBOARD_URL` before sending tokens (see `.github/workflows/coverage.yml`) |

### Repository Secrets

Set these in **Settings > Secrets and variables > Actions > Secrets**:

| Secret | Value |
|---|---|
| `OMNIVORE_API_KEY` | API key from the Omnivore dashboard Settings page |

> **Note:** On a plain local install (no API keys, GitHub OAuth disabled, and
> `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=false`), ingest starts open and starts
> requiring `X-API-Key` as soon as you create your first key. Enabling GitHub
> OAuth or `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` immediately fails closed
> (`401`) even with zero keys. Two consequences worth knowing for non-OAuth
> deployments:
>
> - A non-OAuth dashboard reachable from an untrusted network accepts uploads
>   until you create that first key. Set `OMNIVORE_REQUIRE_API_KEY=true` on the
>   server to require one unconditionally.
> - Deleting your last API key silently *reopens* a non-OAuth instance unless
>   `OMNIVORE_REQUIRE_API_KEY=true` is set.

> **Pin your dashboard host.** Workflows below pass `secrets.GITHUB_TOKEN` to
> the dashboard so it can post PR comments as you. If the URL comes from a
> repository *variable*, anyone who can edit variables — a weaker permission
> than editing secrets — can redirect that token elsewhere. Use `https://`, and
> prefer hardcoding the host or checking it before the upload step. The
> repository's own `coverage.yml` shows the check.

### Permissions

The `GITHUB_TOKEN` is automatically provided by GitHub Actions. Grant `pull-requests: write` for PR comments and `statuses: write` for commit status merge gates:

```yaml
permissions:
  contents: read
  pull-requests: write
  statuses: write
```

## Other Languages

All examples below use the composite action so untrusted branch/repo names are URL-encoded safely and secrets never appear in process arguments.

### Android (JaCoCo XML)

```yaml
- name: Run unit tests with JaCoCo coverage
  run: ./gradlew :app:createDebugUnitTestCoverageReport

- name: Upload coverage
  uses: jkjamies/omnivore/.github/actions/upload-coverage@main
  with:
    # Host hardcoded on purpose: this request carries GITHUB_TOKEN.
    server: https://omnivore.example.com
    project_id: ${{ github.event.repository.name }}
    format: jacoco
    api_key: ${{ secrets.OMNIVORE_API_KEY }}
    github_token: ${{ secrets.GITHUB_TOKEN }}
    files: app/build/reports/coverage/test/debug/report.xml:JVM_UNIT
```

### Go

```yaml
- name: Run tests with coverage
  run: go test -coverprofile=coverage.out ./...

- name: Upload coverage
  uses: jkjamies/omnivore/.github/actions/upload-coverage@main
  with:
    server: https://omnivore.example.com
    project_id: ${{ github.event.repository.name }}
    format: go
    api_key: ${{ secrets.OMNIVORE_API_KEY }}
    github_token: ${{ secrets.GITHUB_TOKEN }}
    files: coverage.out
```

### Rust

```yaml
- name: Install cargo-llvm-cov
  run: cargo install cargo-llvm-cov

- name: Run tests with coverage
  run: cargo llvm-cov --json --output-path=llvm-cov.json

- name: Upload coverage
  uses: jkjamies/omnivore/.github/actions/upload-coverage@main
  with:
    server: https://omnivore.example.com
    project_id: ${{ github.event.repository.name }}
    format: llvm-cov
    api_key: ${{ secrets.OMNIVORE_API_KEY }}
    github_token: ${{ secrets.GITHUB_TOKEN }}
    files: llvm-cov.json
```

### Python

```yaml
- name: Run pytest with coverage
  run: |
    python3 -m coverage run -m pytest
    python3 -m coverage json

- name: Upload coverage
  uses: jkjamies/omnivore/.github/actions/upload-coverage@main
  with:
    server: https://omnivore.example.com
    project_id: ${{ github.event.repository.name }}
    format: python
    api_key: ${{ secrets.OMNIVORE_API_KEY }}
    github_token: ${{ secrets.GITHUB_TOKEN }}
    files: coverage.json
```

## PR Comment & Commit Status Checks

When you pass `github_repo` and `pr_number` query parameters (with a GitHub token), the dashboard posts a Markdown comment on the PR and publishes a GitHub Commit Status check (`omnivore/coverage (<target>)`) when `commit_sha` is present:

- Coverage summary with line/branch rates and PR diff/patch coverage over changed lines
- Delta comparison against the base branch (configurable via `base_branch` param, defaults to `main`)
- Status badge based on the project's configured thresholds (falling back to global defaults of 80% passing / 50% warning)
- Collapsible file breakdown highlighting regressions
- Link to the full report on the dashboard

Comments use series-scoped markers (`(target, source)`), so multiple suites (e.g., unit and instrumented tests) each maintain and update their own PR comment in-place without duplicating or overwriting each other.
