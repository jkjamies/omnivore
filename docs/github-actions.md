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

      # Upload on main branch pushes
      - name: Upload coverage (main)
        if: github.ref == 'refs/heads/main'
        env:
          DASHBOARD_URL: ${{ vars.OMNIVORE_DASHBOARD_URL }}
        run: |
          # Refuse to transmit API keys over plaintext HTTP.
          case "$DASHBOARD_URL" in
            https://*) ;;
            *) echo "::error::OMNIVORE_DASHBOARD_URL must use https://"; exit 1 ;;
          esac
          curl -sS --fail-with-body --max-redirs 0 -X POST \
            "${DASHBOARD_URL%/}/api/v1/ingest/coverage?format=kover&project_id=${{ github.event.repository.name }}&project_name=${{ github.event.repository.name }}&commit_sha=${{ github.sha }}&branch=${{ github.ref_name }}" \
            -H "Content-Type: application/xml" \
            -H "X-API-Key: ${{ secrets.OMNIVORE_API_KEY }}" \
            --data-binary @build/reports/kover/report.xml

      # Upload on PRs with comment
      - name: Upload coverage (PR)
        if: github.event_name == 'pull_request'
        run: |
          # Host hardcoded on purpose: this request carries GITHUB_TOKEN.
          curl -sS --fail-with-body --max-redirs 0 -X POST \
            "https://omnivore.example.com/api/v1/ingest/coverage?format=kover&project_id=${{ github.event.repository.name }}&project_name=${{ github.event.repository.name }}&commit_sha=${{ github.event.pull_request.head.sha }}&branch=${{ github.head_ref }}&github_repo=${{ github.repository }}&pr_number=${{ github.event.pull_request.number }}&base_branch=main" \
            -H "Content-Type: application/xml" \
            -H "X-API-Key: ${{ secrets.OMNIVORE_API_KEY }}" \
            -H "X-GitHub-Token: ${{ secrets.GITHUB_TOKEN }}" \
            --data-binary @build/reports/kover/report.xml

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

Optional inputs: `project_name`, `format` (auto-detected if omitted), `api_key`, `github_token`, `base_branch` (default `main`), and `fail_on_gate` (default `false`). The action automatically detects `commit_sha`, `branch`, `github_repo`, and `pr_number` from GitHub Actions context, enforces HTTPS off-loopback whenever `api_key` or `github_token` is supplied (using `--max-redirs 0` and mode-600 `curl --config` files so secrets never appear in `ps`), and surfaces server `warnings` as GitHub `::warning::` annotations.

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

### Android (JaCoCo XML)

```yaml
- name: Run unit tests with JaCoCo coverage
  run: ./gradlew :app:createDebugUnitTestCoverageReport

- name: Upload coverage
  run: |
    # Host hardcoded on purpose: this request carries GITHUB_TOKEN.
    curl -sS --fail-with-body --max-redirs 0 -X POST \
      "https://omnivore.example.com/api/v1/ingest/coverage?format=jacoco&project_id=${{ github.event.repository.name }}&project_name=${{ github.event.repository.name }}&commit_sha=${{ github.event.pull_request.head.sha || github.sha }}&branch=${{ github.head_ref || github.ref_name }}&github_repo=${{ github.repository }}&pr_number=${{ github.event.pull_request.number }}" \
      -H "X-API-Key: ${{ secrets.OMNIVORE_API_KEY }}" \
      -H "X-GitHub-Token: ${{ secrets.GITHUB_TOKEN }}" \
      --data-binary @app/build/reports/coverage/test/debug/report.xml
```

### Go

```yaml
- name: Run tests with coverage
  run: go test -coverprofile=coverage.out ./...

- name: Upload coverage
  run: |
    # Host hardcoded on purpose: this request carries GITHUB_TOKEN.
    curl -sS --fail-with-body --max-redirs 0 -X POST \
      "https://omnivore.example.com/api/v1/ingest/coverage?format=go&project_id=${{ github.event.repository.name }}&project_name=${{ github.event.repository.name }}&commit_sha=${{ github.event.pull_request.head.sha || github.sha }}&branch=${{ github.head_ref || github.ref_name }}&github_repo=${{ github.repository }}&pr_number=${{ github.event.pull_request.number }}" \
      -H "X-API-Key: ${{ secrets.OMNIVORE_API_KEY }}" \
      -H "X-GitHub-Token: ${{ secrets.GITHUB_TOKEN }}" \
      --data-binary @coverage.out
```

### Rust

```yaml
- name: Install cargo-llvm-cov
  run: cargo install cargo-llvm-cov

- name: Run tests with coverage
  run: cargo llvm-cov --json --output-path=llvm-cov.json

- name: Upload coverage
  run: |
    # Host hardcoded on purpose: this request carries GITHUB_TOKEN.
    curl -sS --fail-with-body --max-redirs 0 -X POST \
      "https://omnivore.example.com/api/v1/ingest/coverage?format=llvm-cov&project_id=${{ github.event.repository.name }}&project_name=${{ github.event.repository.name }}&commit_sha=${{ github.event.pull_request.head.sha || github.sha }}&branch=${{ github.head_ref || github.ref_name }}&github_repo=${{ github.repository }}&pr_number=${{ github.event.pull_request.number }}" \
      -H "Content-Type: application/json" \
      -H "X-API-Key: ${{ secrets.OMNIVORE_API_KEY }}" \
      -H "X-GitHub-Token: ${{ secrets.GITHUB_TOKEN }}" \
      --data-binary @llvm-cov.json
```

### Python

```yaml
- name: Run pytest with coverage
  run: |
    python3 -m coverage run -m pytest
    python3 -m coverage json

- name: Upload coverage
  run: |
    # Host hardcoded on purpose: this request carries GITHUB_TOKEN.
    curl -sS --fail-with-body --max-redirs 0 -X POST \
      "https://omnivore.example.com/api/v1/ingest/coverage?format=python&project_id=${{ github.event.repository.name }}&project_name=${{ github.event.repository.name }}&commit_sha=${{ github.event.pull_request.head.sha || github.sha }}&branch=${{ github.head_ref || github.ref_name }}&github_repo=${{ github.repository }}&pr_number=${{ github.event.pull_request.number }}" \
      -H "Content-Type: application/json" \
      -H "X-API-Key: ${{ secrets.OMNIVORE_API_KEY }}" \
      -H "X-GitHub-Token: ${{ secrets.GITHUB_TOKEN }}" \
      --data-binary @coverage.json
```

## PR Comment & Commit Status Checks

When you pass `github_repo` and `pr_number` query parameters (with a GitHub token), the dashboard posts a Markdown comment on the PR and publishes a GitHub Commit Status check (`omnivore/coverage (<target>)`) when `commit_sha` is present:

- Coverage summary with line/branch rates and PR diff/patch coverage over changed lines
- Delta comparison against the base branch (configurable via `base_branch` param, defaults to `main`)
- Status badge based on the project's configured thresholds (falling back to global defaults of 80% passing / 50% warning)
- Collapsible file breakdown highlighting regressions
- Link to the full report on the dashboard

Comments use series-scoped markers (`(target, source)`), so multiple suites (e.g., unit and instrumented tests) each maintain and update their own PR comment in-place without duplicating or overwriting each other.
