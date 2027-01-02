use crate::model::coverage::{
    CoverageSnapshot, CoverageSummary, FileCoverage, LineCoverage, OmnivoreReport, ProjectInfo,
    source,
};
use crate::parsers::{IngestMeta, ParseError, safe_ratio};
use serde::Deserialize;
use std::collections::BTreeMap;

/// Metadata not present in coverage.py JSON — must be supplied externally.
pub type PythonCoverageMeta = IngestMeta;

/// Top-level coverage.py JSON structure.
#[derive(Deserialize)]
struct CoverageJson {
    meta: CoverageMeta,
    files: BTreeMap<String, FileEntry>,
    totals: TotalsSummary,
}

#[derive(Deserialize)]
struct CoverageMeta {
    #[serde(default)]
    branch_coverage: bool,
}

#[derive(Deserialize)]
struct FileEntry {
    executed_lines: Vec<i32>,
    missing_lines: Vec<i32>,
    #[serde(default)]
    summary: FileSummary,
}

#[derive(Deserialize, Default)]
struct FileSummary {
    #[serde(default)]
    num_branches: Option<i64>,
    #[serde(default)]
    covered_branches: Option<i64>,
    #[serde(default)]
    #[allow(dead_code)]
    missing_branches: Option<i64>,
}

#[derive(Deserialize)]
struct TotalsSummary {
    covered_lines: i64,
    num_statements: i64,
    #[serde(default)]
    num_branches: Option<i64>,
    #[serde(default)]
    covered_branches: Option<i64>,
}

/// Parse a coverage.py JSON report (`coverage json` output).
pub fn parse(
    input: &str,
    meta: &PythonCoverageMeta,
) -> Result<(OmnivoreReport, CoverageSnapshot), ParseError> {
    let cov: CoverageJson = serde_json::from_str(input)
        .map_err(|e| ParseError::PythonCoverage(format!("Invalid JSON: {e}")))?;

    if cov.files.is_empty() {
        return Err(ParseError::PythonCoverage(
            "No files in coverage report".into(),
        ));
    }

    let mut file_coverages: Vec<FileCoverage> = Vec::with_capacity(cov.files.len());

    for (file_name, entry) in cov.files {
        // Build per-line coverage deduplicating any duplicate/overlapping line
        // numbers (executed wins over missing if both list the same line).
        let mut line_map: BTreeMap<i32, i64> = BTreeMap::new();
        for &ln in &entry.missing_lines {
            line_map.entry(ln).or_insert(0);
        }
        for &ln in &entry.executed_lines {
            line_map.insert(ln, 1);
        }

        let mut lines: Vec<LineCoverage> = Vec::with_capacity(line_map.len());
        let mut hit: i64 = 0;
        for (line_number, hit_count) in line_map {
            if hit_count > 0 {
                hit += 1;
            }
            lines.push(LineCoverage {
                line_number,
                hit_count,
            });
        }

        let total = lines.len() as i64;
        let line_rate = safe_ratio(hit, total);

        // coverage.py only populates branch counters when run with
        // `--branch`; without it the fields are absent and the file
        // legitimately contributes no branches.
        let (file_branches_covered, file_branches_total) = if cov.meta.branch_coverage {
            let bt = entry.summary.num_branches.unwrap_or(0).max(0);
            let bc = entry.summary.covered_branches.unwrap_or(0).clamp(0, bt);
            (bc, bt)
        } else {
            (0, 0)
        };
        let branch_rate = safe_ratio(file_branches_covered, file_branches_total);

        file_coverages.push(FileCoverage {
            path: file_name,
            line_rate,
            branch_rate,
            lines,
            branches_covered: file_branches_covered,
            branches_total: file_branches_total,
            source_content: None,
        });
    }

    let lines_total = cov.totals.num_statements.max(0);
    let lines_covered = cov.totals.covered_lines.clamp(0, lines_total);
    let line_rate = safe_ratio(lines_covered, lines_total);

    let (branches_covered, branches_total) = if cov.meta.branch_coverage {
        let bt = cov.totals.num_branches.unwrap_or(0).max(0);
        let bc = cov.totals.covered_branches.unwrap_or(0).clamp(0, bt);
        (bc, bt)
    } else {
        (0, 0)
    };
    let branch_rate = safe_ratio(branches_covered, branches_total);

    let project_id = meta
        .project_id
        .clone()
        .unwrap_or_else(|| "python-project".into());
    let project_name = meta
        .project_name
        .clone()
        .unwrap_or_else(|| "python import".into());
    let target_name = meta
        .target
        .clone()
        .unwrap_or_else(|| crate::model::coverage::target::PYTHON_COVERAGE.into());

    let mut report = OmnivoreReport {
        version: "0.1.0".into(),
        format: "python-coverage".into(),
        project: ProjectInfo {
            id: project_id,
            name: project_name,
            commit_sha: meta.commit_sha.clone(),
            branch: meta.branch.clone(),
            target: target_name,
            source: Some(source::PYTHON_COVERAGE.into()),
        },
        coverage: CoverageSummary {
            line_rate,
            branch_rate,
            lines_covered,
            lines_total,
            branches_covered,
            branches_total,
        },
        files: file_coverages,
    };

    let snapshot = CoverageSnapshot::from_report(&mut report, Some(source::PYTHON_COVERAGE));
    Ok((report, snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_COVERAGE: &str = r#"{
        "meta": {
            "format": 3,
            "version": "7.13.5",
            "timestamp": "2026-03-21T10:00:00",
            "branch_coverage": false,
            "show_contexts": false
        },
        "files": {
            "taskmanager/model.py": {
                "executed_lines": [1, 2, 3, 5, 6, 10, 11],
                "missing_lines": [7, 8, 15],
                "excluded_lines": [],
                "summary": {
                    "covered_lines": 7,
                    "num_statements": 10,
                    "percent_covered": 70.0,
                    "missing_lines": 3,
                    "excluded_lines": 0
                }
            },
            "taskmanager/usecase.py": {
                "executed_lines": [1, 2, 3],
                "missing_lines": [5],
                "excluded_lines": [],
                "summary": {
                    "covered_lines": 3,
                    "num_statements": 4,
                    "percent_covered": 75.0,
                    "missing_lines": 1,
                    "excluded_lines": 0
                }
            }
        },
        "totals": {
            "covered_lines": 10,
            "num_statements": 14,
            "percent_covered": 71.4,
            "missing_lines": 4,
            "excluded_lines": 0
        }
    }"#;

    #[test]
    fn parse_basic() {
        let meta = PythonCoverageMeta {
            project_id: Some("my-python-project".into()),
            project_name: Some("My Python Project".into()),
            commit_sha: Some("abc123".into()),
            branch: Some("main".into()),
            target: None,
        };
        let (report, snapshot) = parse(SAMPLE_COVERAGE, &meta).unwrap();

        assert_eq!(report.format, "python-coverage");
        assert_eq!(report.project.id, "my-python-project");
        assert_eq!(report.files.len(), 2);

        // model.py: 7/10 lines
        assert_eq!(report.files[0].path, "taskmanager/model.py");
        assert_eq!(report.files[0].lines.len(), 10);
        assert!((report.files[0].line_rate - 0.7).abs() < 0.01);

        // Aggregate
        assert_eq!(snapshot.lines_covered, 10);
        assert_eq!(snapshot.lines_total, 14);
        assert_eq!(snapshot.file_count, 2);
    }

    #[test]
    fn parse_with_branches() {
        let input = r#"{
            "meta": { "format": 3, "version": "7.13.5", "branch_coverage": true },
            "files": {
                "foo.py": {
                    "executed_lines": [1, 2, 3],
                    "missing_lines": [5],
                    "excluded_lines": [],
                    "summary": {
                        "covered_lines": 3,
                        "num_statements": 4,
                        "num_branches": 4,
                        "covered_branches": 3,
                        "missing_branches": 1
                    },
                    "executed_branches": [[2, 3], [2, 5], [3, 1]],
                    "missing_branches": [[3, 5]]
                }
            },
            "totals": {
                "covered_lines": 3,
                "num_statements": 4,
                "num_branches": 4,
                "covered_branches": 3,
                "missing_branches": 1
            }
        }"#;
        let meta = PythonCoverageMeta::default();
        let (report, snapshot) = parse(input, &meta).unwrap();

        assert_eq!(snapshot.branches_total, 4);
        assert_eq!(snapshot.branches_covered, 3);
        assert!((report.files[0].branch_rate - 0.75).abs() < 0.01);
    }

    #[test]
    fn parse_empty_files_fails() {
        let input = r#"{
            "meta": { "format": 3, "version": "7.0" },
            "files": {},
            "totals": { "covered_lines": 0, "num_statements": 0 }
        }"#;
        let meta = PythonCoverageMeta::default();
        assert!(parse(input, &meta).is_err());
    }

    #[test]
    fn parse_defaults_project_info() {
        let input = r#"{
            "meta": { "format": 3, "version": "7.0" },
            "files": {
                "foo.py": {
                    "executed_lines": [1],
                    "missing_lines": [],
                    "excluded_lines": [],
                    "summary": {}
                }
            },
            "totals": { "covered_lines": 1, "num_statements": 1 }
        }"#;
        let meta = PythonCoverageMeta::default();
        let (report, _) = parse(input, &meta).unwrap();
        assert_eq!(report.project.id, "python-project");
        assert_eq!(report.project.name, "python import");
    }
}
