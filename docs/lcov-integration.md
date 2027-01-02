# lcov Integration

Upload coverage data from any tool that produces lcov trace files.

## Supported Tools

| Language | Tool | Command |
|---|---|---|
| C/C++ | gcov + lcov | `lcov --capture --directory . --output-file coverage.lcov` |
| Python | coverage.py | `coverage lcov -o coverage.lcov` |
| JavaScript / TypeScript | c8 / nyc / Vitest | `c8 --reporter=lcov npm test` |

> **Go projects:** Use Omnivore's native Go coverprofile parser (`?format=go`) directly with `go test -coverprofile=coverage.out ./...` instead of converting to lcov.

## Upload

Always use `--data-binary` (not `-d`) with `curl` so newlines in the lcov trace file are preserved:

```sh
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?\
format=lcov&\
project_id=my-app&\
project_name=My+App&\
commit_sha=$(git rev-parse HEAD)&\
branch=$(git branch --show-current)" \
  --data-binary @coverage.lcov
```

### Required Parameters

| Parameter | Description |
|---|---|
| `project_id` | Unique project identifier (used for grouping snapshots) |

### Optional Parameters

| Parameter | Default | Description |
|---|---|---|
| `format` | *(auto-detected)* | `lcov` |
| `target` | `LCOV` | Custom execution target / flag (1–64 chars of ASCII letters, digits, `_`, `-`) |
| `project_name` | `"lcov import"` | Display name on the dashboard |
| `commit_sha` | — | Git commit SHA |
| `branch` | — | Git branch name |
| `github_repo` | — | GitHub repo slug for PR comments (e.g., `owner/repo`) |
| `pr_number` | — | PR number to comment on |
| `base_branch` | `main` | Branch to compare against for delta |

When authentication is enabled (API keys, OAuth, or `OMNIVORE_REQUIRE_API_KEY=true`), pass `-H "X-API-Key: <key>"` (or `-H "Authorization: Bearer <key>"`). Pass `-H "X-GitHub-Token: <token>"` alongside `github_repo` and `pr_number` for PR comments and commit status checks.

## lcov Format Reference

The parser supports these lcov records:

| Record | Description | Example |
|---|---|---|
| `TN:` | Test name (ignored) | `TN:unit-tests` |
| `SF:` | Source file path | `SF:src/main.c` |
| `DA:` | Line execution count | `DA:10,5` (line 10, hit 5 times) |
| `BRDA:` | Branch data | `BRDA:15,0,0,1` (line 15, branch taken) |
| `BRF:` | Branches found | `BRF:4` |
| `BRH:` | Branches hit | `BRH:3` |
| `end_of_record` | End of file block | |

`LF`, `LH`, `FN`, `FNDA`, `FNF`, and `FNH` records are ignored — line totals and coverage are derived directly from `DA` records. Repeated `SF:` blocks and duplicate `DA:`/`BRDA:` entries for the same file are merged automatically without double-counting.

## C/C++ Example

```sh
# Compile with coverage
gcc -fprofile-arcs -ftest-coverage -o myapp myapp.c

# Run tests
./myapp

# Generate lcov
lcov --capture --directory . --output-file coverage.lcov
lcov --remove coverage.lcov '/usr/*' --output-file coverage.lcov

# Upload
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?\
format=lcov&project_id=my-c-app&project_name=My+C+App" \
  --data-binary @coverage.lcov
```

## GitHub Actions

See [GitHub Actions Integration](github-actions.md) for CI workflow examples.
