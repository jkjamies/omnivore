use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Canonical provenance identifiers — which tool produced the coverage data.
///
/// This is orthogonal to [`CoverageTarget`]: `target` describes *where/how* the
/// code ran (JVM unit tests, instrumented, iOS…), while `source` records *who
/// measured it* (the Omnivore agent, Kover, JaCoCo, llvm-cov…). Keeping the two
/// separate lets a project host coverage from several tools without conflating
/// their trends.
pub mod source {
    pub const OMNIVORE_AGENT: &str = "omnivore-agent";
    pub const KOVER: &str = "kover";
    pub const JACOCO: &str = "jacoco";
    pub const LLVM_COV: &str = "llvm-cov";
    pub const LCOV: &str = "lcov";
    pub const GO: &str = "go";
    pub const PYTHON_COVERAGE: &str = "python-coverage";
    pub const COBERTURA: &str = "cobertura";
}

/// The largest line number any real source file can plausibly have.
///
/// Coverage line numbers are `i32` and, until this bound existed, were taken
/// entirely on trust from the uploaded report. Nothing rejected
/// `{"lineNumber": 2000000000}`, and nothing downstream expected it — the file
/// coverage page renders a row per line from 1 to the highest line it sees, so
/// a single such record turned every later *read* of that page into an attempt
/// to allocate two billion rows. Ingest is unauthenticated on a default
/// install, the record is persisted, and the victim is whoever opens the page
/// next. That made a one-line upload a durable denial of service.
///
/// Two million is far above any real file (the largest generated sources in the
/// wild are low hundreds of thousands of lines) and far below the point where
/// anything downstream struggles.
pub const MAX_LINE_NUMBER: i32 = 2_000_000;

/// Omnivore native JSON report format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmnivoreReport {
    pub version: String,
    pub format: String,
    pub project: ProjectInfo,
    pub coverage: CoverageSummary,
    pub files: Vec<FileCoverage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInfo {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Execution target / flag (e.g., `JVM_UNIT`, `ANDROID_INSTRUMENTED`,
    /// `unit`, `integration`). Accepts any validated target/flag string so
    /// polyglot projects can partition coverage suites freely.
    pub target: String,
    /// Provenance — which tool produced this report (see [`source`]). Optional in
    /// the wire format; defaults to the Omnivore agent when a report omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Well-known canonical target names (kept for defaults and legacy aliases;
/// any validated target/flag string is accepted by the API).
pub mod target {
    pub const JVM_UNIT: &str = "JVM_UNIT";
    pub const ANDROID_INSTRUMENTED: &str = "ANDROID_INSTRUMENTED";
    pub const IOS_UNIT: &str = "IOS_UNIT";
    pub const KOTLIN_NATIVE: &str = "KOTLIN_NATIVE";
    pub const COMPOSITE: &str = "COMPOSITE";
    pub const RUST_LLVM_COV: &str = "RUST_LLVM_COV";
    pub const GO_COVER: &str = "GO_COVER";
    pub const PYTHON_COVERAGE: &str = "PYTHON_COVERAGE";
    pub const LCOV: &str = "LCOV";
    pub const COBERTURA: &str = "COBERTURA";

    /// Normalize legacy PascalCase aliases (e.g. `JvmUnit` → `JVM_UNIT`) while
    /// preserving custom flags (e.g. `unit`, `integration`, `e2e`) as-is.
    pub fn normalize(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if !crate::validation::is_valid_target(trimmed) {
            return None;
        }
        let canonical = match trimmed.to_ascii_uppercase().replace('-', "_").as_str() {
            "JVM_UNIT" | "JVMUNIT" => JVM_UNIT,
            "ANDROID_INSTRUMENTED" | "ANDROIDINSTRUMENTED" => ANDROID_INSTRUMENTED,
            "IOS_UNIT" | "IOSUNIT" => IOS_UNIT,
            "KOTLIN_NATIVE" | "KOTLINNATIVE" => KOTLIN_NATIVE,
            "COMPOSITE" => COMPOSITE,
            "RUST_LLVM_COV" | "RUSTLLVMCOV" => RUST_LLVM_COV,
            "GO_COVER" | "GOCOVER" => GO_COVER,
            "PYTHON_COVERAGE" | "PYTHONCOVERAGE" => PYTHON_COVERAGE,
            "LCOV" => LCOV,
            "COBERTURA" => COBERTURA,
            _ => return Some(trimmed.to_string()),
        };
        Some(canonical.to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverageSummary {
    pub line_rate: f64,
    pub branch_rate: f64,
    pub lines_covered: i64,
    pub lines_total: i64,
    pub branches_covered: i64,
    pub branches_total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileCoverage {
    pub path: String,
    pub line_rate: f64,
    pub branch_rate: f64,
    pub lines: Vec<LineCoverage>,
    /// Branch edges covered / total for this file.
    ///
    /// Required to aggregate branch coverage correctly. Rolling a directory or
    /// project rate up from per-file `branch_rate` values yields an unweighted
    /// mean, in which a 3-branch file counts as much as a 300-branch one — see
    /// [`FileCoverage::branch_totals`].
    ///
    /// Defaults to 0 so reports from older producers still deserialize; use
    /// [`FileCoverage::has_branch_counts`] to tell "no branches" from "producer
    /// didn't tell us".
    #[serde(default)]
    pub branches_covered: i64,
    #[serde(default)]
    pub branches_total: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_content: Option<String>,
}

/// Maximum size (in bytes) of an embedded `FileCoverage::source_content` field
/// accepted from an Omnivore JSON report (matches `github::source::MAX_SOURCE_BYTES`).
pub const MAX_EMBEDDED_SOURCE_BYTES: usize = 2 * 1024 * 1024;

/// Lightweight projection of [`FileCoverage`] for hot paths that only need
/// per-file rates (deltas, export distributions) without allocating per-line
/// vectors or embedded source text during JSON deserialization.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileRateSummary {
    pub path: String,
    pub line_rate: f64,
    #[serde(default)]
    pub branch_rate: f64,
}

impl FileCoverage {
    /// Whether this file carries real branch counts.
    ///
    /// A file legitimately without branches and a file from a producer that
    /// never reported counts both show `branches_total == 0`. They are only
    /// distinguishable by whether *any* file in the snapshot has counts, which
    /// is what [`branch_totals`](Self::branch_totals) handles for a collection.
    pub fn has_branch_counts(&self) -> bool {
        self.branches_total > 0
    }

    /// Sum `(covered, total)` branch edges across files using saturating arithmetic.
    ///
    /// Returns `None` when no file reports any branches, which means the
    /// producer predates per-file branch counts — callers should then fall back
    /// to the snapshot-level totals rather than silently reporting 0%.
    pub fn branch_totals(files: &[FileCoverage]) -> Option<(i64, i64)> {
        let covered: i64 = files
            .iter()
            .fold(0i64, |acc, f| acc.saturating_add(f.branches_covered.max(0)));
        let total: i64 = files
            .iter()
            .fold(0i64, |acc, f| acc.saturating_add(f.branches_total.max(0)));
        if total > 0 {
            Some((covered.min(total), total))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineCoverage {
    pub line_number: i32,
    pub hit_count: i64,
}

impl OmnivoreReport {
    /// Discard line records that cannot describe a real source line.
    ///
    /// Returns how many were dropped, so the caller can say so rather than
    /// silently changing the numbers.
    ///
    /// A line number outside `1..=MAX_LINE_NUMBER` is not "unusual coverage" —
    /// it is malformed or hostile input, and there is no reading of it that
    /// produces a useful report. Dropping is preferable to rejecting the whole
    /// upload: a genuinely broken producer should still get the coverage it
    /// measured correctly, and an attacker gets nothing either way.
    pub fn drop_implausible_lines(&mut self) -> usize {
        let plausible = |n: i32| (1..=MAX_LINE_NUMBER).contains(&n);
        let mut dropped = 0;
        for file in &mut self.files {
            let before = file.lines.len();
            file.lines.retain(|l| plausible(l.line_number));
            if file.lines.len() != before {
                dropped += before - file.lines.len();
                // Keep the file's rate consistent with the lines it still has.
                let covered = file.lines.iter().filter(|l| l.hit_count > 0).count();
                file.line_rate = if file.lines.is_empty() {
                    0.0
                } else {
                    covered as f64 / file.lines.len() as f64
                };
            }
        }
        if dropped > 0 {
            // A report carrying impossible line numbers has already shown its
            // summary can't be trusted, so derive the line totals from the
            // records that survived — the same lines the file page will show.
            let c = &mut self.coverage;
            c.lines_total = self
                .files
                .iter()
                .fold(0i64, |acc, f| acc.saturating_add(f.lines.len() as i64));
            c.lines_covered = self.files.iter().fold(0i64, |acc, f| {
                acc.saturating_add(f.lines.iter().filter(|l| l.hit_count > 0).count() as i64)
            });
            c.line_rate = if c.lines_total > 0 {
                c.lines_covered as f64 / c.lines_total as f64
            } else {
                0.0
            };
            tracing::warn!(
                dropped,
                max_line_number = MAX_LINE_NUMBER,
                "Ignored coverage records with implausible line numbers"
            );
        }
        dropped
    }

    /// Normalize non-finite rates, negative counts, and oversized embedded
    /// source blobs so untrusted reports (especially Omnivore JSON) cannot
    /// persist `NaN`, `Infinity`, negative hit counts, or multi-megabyte
    /// newline payloads into SQLite or SVG/HTML templates.
    pub fn sanitize_values(&mut self) {
        let clean_rate = |r: f64| {
            if r.is_finite() {
                r.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };

        for file in &mut self.files {
            for line in &mut file.lines {
                if line.hit_count < 0 {
                    line.hit_count = 0;
                }
            }
            file.line_rate = clean_rate(file.line_rate);
            file.branch_rate = clean_rate(file.branch_rate);
            file.branches_total = file.branches_total.max(0);
            file.branches_covered = file.branches_covered.clamp(0, file.branches_total);
            if let Some(ref src) = file.source_content
                && src.len() > MAX_EMBEDDED_SOURCE_BYTES
            {
                tracing::warn!(
                    path = %file.path,
                    bytes = src.len(),
                    limit = MAX_EMBEDDED_SOURCE_BYTES,
                    "Dropped oversized embedded source_content from coverage report"
                );
                file.source_content = None;
            }
        }

        let c = &mut self.coverage;
        c.line_rate = clean_rate(c.line_rate);
        c.branch_rate = clean_rate(c.branch_rate);
        c.lines_total = c.lines_total.max(0);
        c.lines_covered = c.lines_covered.clamp(0, c.lines_total);
        c.branches_total = c.branches_total.max(0);
        c.branches_covered = c.branches_covered.clamp(0, c.branches_total);
    }
}

/// Stored coverage snapshot — what we persist in the database.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoverageSnapshot {
    pub id: String,
    pub project_id: String,
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
    pub target: String,
    /// Provenance — which tool produced this snapshot (see [`source`]).
    pub source: String,
    pub line_rate: f64,
    pub branch_rate: f64,
    pub lines_covered: i64,
    pub lines_total: i64,
    pub branches_covered: i64,
    pub branches_total: i64,
    pub file_count: i64,
    pub created_at: DateTime<Utc>,
    /// Full file-level coverage stored as JSON blob
    pub files_json: Option<String>,
}

/// Lightweight snapshot metadata without `files_json`.
///
/// Used by list, trend, badge, and embed paths so they never read or parse
/// multi-megabyte file blobs from SQLite just to render summary rates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotSummary {
    pub id: String,
    pub project_id: String,
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
    pub target: String,
    pub source: String,
    pub line_rate: f64,
    pub branch_rate: f64,
    pub lines_covered: i64,
    pub lines_total: i64,
    pub branches_covered: i64,
    pub branches_total: i64,
    pub file_count: i64,
    pub created_at: DateTime<Utc>,
}

impl CoverageSnapshot {
    /// Build a storable snapshot from a normalized report.
    ///
    /// Takes `&mut` so it can sanitize implausible line numbers first. Every
    /// parser funnels through here on its way to storage, ensuring line-number
    /// bounds are enforced uniformly before `files_json` is serialized. A
    /// `None`/empty `source` argument falls back to the report's own
    /// `project.source`, then to [`source::OMNIVORE_AGENT`].
    pub fn from_report(report: &mut OmnivoreReport, source: Option<&str>) -> Self {
        report.drop_implausible_lines();
        report.sanitize_values();

        let files_json = serde_json::to_string(&report.files).ok();

        let source = source
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or_else(|| report.project.source.clone().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| source::OMNIVORE_AGENT.to_string());

        CoverageSnapshot {
            id: Uuid::new_v4().to_string(),
            project_id: report.project.id.clone(),
            commit_sha: report.project.commit_sha.clone(),
            branch: report.project.branch.clone(),
            target: report.project.target.clone(),
            source,
            line_rate: report.coverage.line_rate,
            branch_rate: report.coverage.branch_rate,
            lines_covered: report.coverage.lines_covered,
            lines_total: report.coverage.lines_total,
            branches_covered: report.coverage.branches_covered,
            branches_total: report.coverage.branches_total,
            file_count: report.files.len() as i64,
            created_at: Utc::now(),
            files_json,
        }
    }
}
