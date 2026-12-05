# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

Omnivore — self-hosted polyglot code coverage dashboard (Rust + Axum + Askama + SQLite). Ingests Kover XML, JaCoCo XML, llvm-cov JSON, Go coverprofile, Python coverage.py JSON, lcov, and Omnivore JSON formats.

## Architecture

```
dashboard/                       REST API + HTMX frontend (Rust workspace, Axum + Askama + SQLite)
test-rigs/
  kmp-test-rig/                  Multi-module Kotlin/JVM sample (Kover XML → dashboard)
  android-test-rig/              Multi-module Android sample (JaCoCo XML → dashboard)
  rust-test-rig/                 Rust workspace sample (native llvm-cov JSON → dashboard)
  go-test-rig/                   Go module sample (native coverprofile & lcov → dashboard)
  python-test-rig/               Python package sample (native coverage.py JSON → dashboard)
.github/workflows/               CI workflows (dashboard.yml, coverage.yml, android.yml, secrets-check.yml)
.github/actions/upload-coverage/ Reusable GitHub Action for uploading coverage reports
```

Each sub-project has its own `CLAUDE.md` with detailed architecture, build commands, and conventions. See those for component-specific guidance.

**Data flow:** Project runs tests with its ecosystem coverage tool (Kover, JaCoCo, cargo-llvm-cov, Go coverprofile, coverage.py, lcov) → uploads report to `POST /api/v1/ingest/coverage` → dashboard normalizes and stores snapshot in SQLite → HTMX frontend displays trends, hotspots, file trees, and posts PR comments.

## Quick Reference

### Build Everything

```sh
# Dashboard (Rust 2024 edition)
# sqlx checks every query at COMPILE time against a real database, so the
# tables must exist before `cargo build` — create them from the shared schema.
# Do not try to "run the server once" first; it cannot be built without this.
cd dashboard \
  && sqlite3 omnivore.db < crates/omnivore-core/schema.sql \
  && DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo build

# KMP sample rig (Kover XML)
cd test-rigs/kmp-test-rig && ./gradlew koverXmlReport

# Android sample rig (JaCoCo XML)
cd test-rigs/android-test-rig && ./gradlew :app:createDebugUnitTestCoverageReport :domain:jacocoTestReport :data:jacocoTestReport :common:jacocoTestReport

# Rust sample rig (requires cargo-llvm-cov)
cd test-rigs/rust-test-rig && cargo llvm-cov --json > coverage.json

# Go sample rig
cd test-rigs/go-test-rig && go test -coverprofile=coverage.out ./...

# Python sample rig (requires pytest + coverage)
cd test-rigs/python-test-rig && python3 -m coverage run -m pytest tests/ && python3 -m coverage json
```

### Run Tests

```sh
# Dashboard — all tests (needs the schema applied, as above)
cd dashboard && DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo test

# Dashboard — single test
cd dashboard && DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo test test_ingest_omnivore_format
```

### Run Dashboard Locally

```sh
cd dashboard && DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo run
# Starts on http://localhost:3000
```

### End-to-End Flow (test-rig → dashboard)

```sh
# 1. Start dashboard (separate terminal)
cd dashboard && DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo run

# 2. KMP rig (Kover XML → dashboard)
cd test-rigs/kmp-test-rig && ./gradlew koverXmlReport
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=kover&project_id=kmp-test-rig&project_name=KMP+Test+Rig" \
  --data-binary @build/reports/kover/report.xml

# 3. Android rig (JaCoCo XML → dashboard)
cd test-rigs/android-test-rig && ./gradlew :app:createDebugUnitTestCoverageReport
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=jacoco&project_id=android-test-rig&project_name=Android+Test+Rig" \
  --data-binary @app/build/reports/coverage/test/debug/report.xml

# 4. Rust rig (native llvm-cov JSON → dashboard)
cd test-rigs/rust-test-rig && cargo llvm-cov --json > coverage.json
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=llvm-cov&project_id=rust-test-rig&project_name=Rust+Test+Rig" \
  --data-binary @coverage.json

# 5. Go rig (native coverprofile → dashboard)
cd test-rigs/go-test-rig && go test -coverprofile=coverage.out ./...
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=go&project_id=go-test-rig&project_name=Go+Test+Rig" \
  --data-binary @coverage.out

# 6. Python rig (native coverage.py JSON → dashboard)
cd test-rigs/python-test-rig && python3 -m coverage run -m pytest tests/ && python3 -m coverage json
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=python&project_id=python-test-rig&project_name=Python+Test+Rig" \
  --data-binary @coverage.json
```

## Conventions

- Project name: **Omnivore** (everywhere)
- License: **Apache-2.0**
- Version: `0.1.0` (dashboard)
- Coverage targets: `JVM_UNIT`, `ANDROID_INSTRUMENTED`, `IOS_UNIT`, `KOTLIN_NATIVE`, `COMPOSITE`, `RUST_LLVM_COV`, `GO_COVER`, `PYTHON_COVERAGE`, `LCOV`
- **Target vs. source:** `target` is *where* code ran, `source` is *which tool* measured it (`kover`, `jacoco`, `llvm-cov`, `go`, `python-coverage`, `lcov`, …). The `(target, source)` pair is the "series" the dashboard trends, prunes, and reports on — never treat "the project's latest snapshot" as meaningful when several series exist.

## CI/CD

- **`dashboard.yml`** — dashboard changes: build, test, `docker build`, and a health smoke test
- **`coverage.yml`** — push to `main` + PRs: build `kmp-test-rig`, generate Kover XML, upload to dashboard
- **`android.yml`** — `android-test-rig` changes: runs unit tests and verifies JaCoCo XML report generation across all modules
- **`secrets-check.yml`** — fails CI if any `omni_...` API key is committed to a tracked file

`dashboard.yml` runs `cargo fmt`/`clippy` as advisory (`continue-on-error`) because the tree predates any such gate; `cargo test` and the Docker build gate. Run `cargo fmt --all` once, then make both hard failures.

## Reviewing this codebase

`docs/CODEBASE-REVIEW.md` is the standing record of known defects, why they mattered, and what was done about them. Read it before changing coverage computation or authorization.

Key invariant to keep in mind:
- **Both access controls default to open.** GitHub OAuth gates reading, API keys gate writing, and they are independent. The server logs its effective posture at startup.
