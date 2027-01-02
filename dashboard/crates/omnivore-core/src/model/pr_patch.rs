use crate::github::PatchFileUncovered;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Persisted PR diff/patch coverage result for a `(project, pr_number, target, source)` tuple.
///
/// Stored during ingest whenever GitHub PR diff coverage is computed so coding
/// agents (via `/mcp`) and API clients can inspect uncovered changed lines
/// without re-fetching diffs from GitHub.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrPatchRecord {
    pub project_id: String,
    pub pr_number: i64,
    pub target: String,
    pub source: String,
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
    pub lines_covered: i64,
    pub lines_total: i64,
    pub line_rate: f64,
    pub uncovered_files: Vec<PatchFileUncovered>,
    pub updated_at: DateTime<Utc>,
}

/// Collapse sorted/unsorted 1-indexed line numbers into compact contiguous ranges
/// (e.g. `[1, 2, 3, 7, 10, 11]` -> `["1-3", "7", "10-11"]`).
pub fn compact_line_ranges(lines: &[i32]) -> Vec<String> {
    if lines.is_empty() {
        return Vec::new();
    }
    let mut sorted = lines.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut ranges = Vec::new();
    let mut start = sorted[0];
    let mut end = sorted[0];

    for &line in &sorted[1..] {
        if end.checked_add(1) == Some(line) {
            end = line;
        } else {
            ranges.push(format_range(start, end));
            start = line;
            end = line;
        }
    }
    ranges.push(format_range(start, end));
    ranges
}

fn format_range(start: i32, end: i32) -> String {
    if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacts_contiguous_and_single_lines() {
        assert_eq!(compact_line_ranges(&[]), Vec::<String>::new());
        assert_eq!(compact_line_ranges(&[5]), vec!["5"]);
        assert_eq!(
            compact_line_ranges(&[12, 10, 11, 4, 2, 3, 4, 20]),
            vec!["2-4", "10-12", "20"]
        );
    }
}
