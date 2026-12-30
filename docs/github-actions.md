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
        run: |
          curl -sS --fail-with-body -X POST \
            "${{ vars.OMNIVORE_DASHBOARD_URL }}/api/v1/ingest/coverage?format=kover&project_id=${{ github.event.repository.name }}&project_name=${{ github.event.repository.name }}&commit_sha=${{ github.sha }}&branch=${{ github.ref_name }}" \
            -H "Content-Type: application/xml" \
            -H "X-API-Key: ${{ secrets.OMNIVORE_API_KEY }}" \
            --data-binary @build/reports/kover/report.xml

      # Upload on PRs with comment
      - name: Upload coverage (PR)
        if: github.event_name == 'pull_request'
        run: |
          # Host hardcoded on purpose: this request carries GITHUB_TOKEN.
          curl -sS --fail-with-body -X POST \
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

For non-GitHub CI providers (GitLab CI, Buildkite, CircleCI, Jenkins), use the built-in `omnivore-dashboard upload` CLI subcommand from the release binary or Docker image (`omnivore-dashboard upload --help`).

## Setup

### Repository Variables

Set these in **Settings > Secrets and variables > Actions > Variables**:

| Variable | Value |
|---|---|
| `OMNIVORE_DASHBOARD_URL` | Your dashboard URL (e.g., `https://omnivore.example.com`) |

### Repository Secrets

Set these in **Settings > Secrets and variables > Actions > Secrets**:

| Secret | Value |
|---|---|
| `OMNIVORE_API_KEY` | API key from the Omnivore dashboard Settings page |

> **Note:** API key authentication is optional by default — while no keys exist
> on the dashboard the ingest endpoint is open, and it starts requiring
> `X-API-Key` as soon as you create your first key. Two consequences worth
> knowing:
>
> - A dashboard reachable from an untrusted network accepts uploads from anyone
>   until you create that first key. Set `OMNIVORE_REQUIRE_API_KEY=true` on the
>   server to require one unconditionally.
> - Deleting your last API key silently *reopens* the instance. The same
>   variable prevents that.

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
    curl -sS --fail-with-body -X POST \
      "https://omnivore.example.com/api/v1/ingest/coverage?format=jacoco&project_id=${{ github.event.repository.name }}&project_name=${{ github.event.repository.name }}&commit_sha=${{ github.sha }}&branch=${{ github.ref_name }}&github_repo=${{ github.repository }}&pr_number=${{ github.event.pull_request.number }}" \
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
    curl -sS --fail-with-body -X POST \
      "https://omnivore.example.com/api/v1/ingest/coverage?format=go&project_id=${{ github.event.repository.name }}&project_name=${{ github.event.repository.name }}&commit_sha=${{ github.sha }}&branch=${{ github.ref_name }}&github_repo=${{ github.repository }}&pr_number=${{ github.event.pull_request.number }}" \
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
    curl -sS --fail-with-body -X POST \
      "https://omnivore.example.com/api/v1/ingest/coverage?format=llvm-cov&project_id=${{ github.event.repository.name }}&project_name=${{ github.event.repository.name }}&commit_sha=${{ github.sha }}&branch=${{ github.ref_name }}&github_repo=${{ github.repository }}&pr_number=${{ github.event.pull_request.number }}" \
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
    curl -sS --fail-with-body -X POST \
      "https://omnivore.example.com/api/v1/ingest/coverage?format=python&project_id=${{ github.event.repository.name }}&project_name=${{ github.event.repository.name }}&commit_sha=${{ github.sha }}&branch=${{ github.ref_name }}&github_repo=${{ github.repository }}&pr_number=${{ github.event.pull_request.number }}" \
      -H "Content-Type: application/json" \
      -H "X-API-Key: ${{ secrets.OMNIVORE_API_KEY }}" \
      -H "X-GitHub-Token: ${{ secrets.GITHUB_TOKEN }}" \
      --data-binary @coverage.json
```

## PR Comment

When you pass `github_repo` and `pr_number` query parameters, the dashboard posts a Markdown comment on the PR:

- Coverage summary with line/branch rates
- Delta comparison against the base branch (configurable via `base_branch` param, defaults to `main`)
- Status badge: passing (>= 80%), warning (>= 50%), failing (< 50%)
- Collapsible file breakdown highlighting regressions
- Link to the full report on the dashboard

On subsequent pushes, the comment is updated in-place rather than creating duplicates.
