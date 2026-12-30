# Contributing to Omnivore

Thank you for your interest in contributing to Omnivore!

## Prerequisites

- **Rust** 1.94+ (`rustup` recommended)
- **`sqlite3`** CLI (used to initialize the compile-time schema database for `sqlx`)
- **Docker** (optional, for verifying container builds)

## Local Development Setup

`sqlx` verifies every `query!` / `query_as!` macro against a live SQLite database at compile time, so you must initialize a local database from `schema.sql` before building:

```sh
cd dashboard
sqlite3 omnivore.db < crates/omnivore-core/schema.sql
DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo build
```

Run the server locally:

```sh
DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo run
# Dashboard: http://localhost:3000 | MCP: http://localhost:3000/mcp
```

## Verification Checklist

Before opening a pull request, run all CI checks locally from `dashboard/`:

```sh
cargo fmt --all --check
DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo clippy --all-targets -- -D warnings
DATABASE_URL="sqlite:omnivore.db?mode=rwc" cargo test --all-targets
```

> **Note:** Remove any temporary `*.db*` files before committing (they are gitignored).

## Conventions

- **Schema changes:** `crates/omnivore-core/schema.sql` is the source of truth for fresh installs. Any new column added to an existing table must also have a guarded `ALTER TABLE` migration in `Database::run_migrations` (`crates/omnivore-core/src/storage/db.rs`) and a migration test.
- **Test isolation:** Do not mutate process-wide environment variables inside concurrent `#[tokio::test]` tests unless serialized behind a mutex; prefer plumbing non-default settings through constructors/builders.
- **Series isolation:** Coverage trends, ratchets, and retention are keyed on `(project_id, target, source)` so reports from different tools never mix.
- **No external CDNs:** Keep all frontend assets self-hosted under `crates/omnivore-server/static/`.

## License

By contributing to Omnivore, you agree that your contributions will be licensed under the **GNU Affero General Public License v3.0 (`AGPL-3.0-only`)**. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
