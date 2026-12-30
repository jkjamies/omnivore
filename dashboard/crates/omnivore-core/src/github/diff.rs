//! PR diff / patch coverage computation.
//!
//! Intersects added/modified line numbers from unified diff hunks against a
//! coverage snapshot's per-file executable line data so PR comments and merge
//! gates report coverage specifically on the lines changed by the pull request.

use crate::model::coverage::FileCoverage;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

/// Coverage computed strictly over executable lines added or modified in a PR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PatchCoverage {
    pub lines_covered: usize,
    pub lines_total: usize,
    pub line_rate: f64,
    pub uncovered_files: Vec<PatchFileUncovered>,
}

/// Per-file breakdown of uncovered changed lines in a PR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PatchFileUncovered {
    pub path: String,
    pub uncovered_lines: Vec<i32>,
    pub lines_covered: usize,
    pub lines_total: usize,
}

/// Extract 1-indexed added/modified line numbers from a GitHub unified diff
/// `patch` string (the per-file patch returned by `/pulls/{number}/files`).
pub fn parse_added_lines_from_patch(patch: &str) -> Vec<i32> {
    let mut added = BTreeSet::new();
    let mut current_line: Option<i32> = None;

    for raw_line in patch.lines() {
        if let Some(start) = parse_hunk_new_start(raw_line) {
            current_line = Some(start);
            continue;
        }

        let Some(line_no) = current_line else {
            continue;
        };

        if raw_line.starts_with('+') && !raw_line.starts_with("+++") {
            if line_no > 0 {
                added.insert(line_no);
            }
            current_line = Some(line_no + 1);
        } else if raw_line.starts_with('-') && !raw_line.starts_with("---") {
            // Deletion from old file does not advance the new-file line counter.
        } else if raw_line.starts_with('\\') {
            // "\ No newline at end of file" does not advance line numbers.
        } else {
            // Context line (starts with space or empty context line) advances new-file counter.
            current_line = Some(line_no + 1);
        }
    }

    added.into_iter().collect()
}

/// Parse the `+start[,count]` section of a unified diff hunk header:
/// `@@ -10,5 +20,7 @@ fn foo()` -> `Some(20)`.
fn parse_hunk_new_start(line: &str) -> Option<i32> {
    let rest = line.strip_prefix("@@ ")?;
    let header_end = rest.find(" @@")?;
    let header = &rest[..header_end];
    let plus_part = header.split_whitespace().find(|tok| tok.starts_with('+'))?;
    let start_str = plus_part.trim_start_matches('+').split(',').next()?;
    start_str.parse::<i32>().ok()
}

/// Intersect PR changed lines with per-file coverage records.
///
/// Returns `None` when none of the changed lines correspond to instrumented
/// executable lines in `coverage_files` (e.g. a docs- or config-only PR).
pub fn compute_patch_coverage(
    changed_files: &[(String, Vec<i32>)],
    coverage_files: &[FileCoverage],
    source_root: Option<&str>,
) -> Option<PatchCoverage> {
    if changed_files.is_empty() || coverage_files.is_empty() {
        return None;
    }

    let normalized_root = source_root
        .map(|r| r.trim().replace('\\', "/").trim_matches('/').to_string())
        .filter(|r| !r.is_empty());

    let mut total_covered: usize = 0;
    let mut total_lines: usize = 0;
    let mut uncovered_files: Vec<PatchFileUncovered> = Vec::new();

    for (repo_path, changed_lines) in changed_files {
        if changed_lines.is_empty() {
            continue;
        }
        let Some(cov_file) =
            match_coverage_file(repo_path, coverage_files, normalized_root.as_deref())
        else {
            continue;
        };

        let line_hits: HashMap<i32, i64> = cov_file
            .lines
            .iter()
            .map(|l| (l.line_number, l.hit_count))
            .collect();

        let mut file_covered: usize = 0;
        let mut file_total: usize = 0;
        let mut file_uncovered: Vec<i32> = Vec::new();

        for &line_no in changed_lines {
            if let Some(&hits) = line_hits.get(&line_no) {
                file_total += 1;
                if hits > 0 {
                    file_covered += 1;
                } else {
                    file_uncovered.push(line_no);
                }
            }
        }

        if file_total > 0 {
            total_covered += file_covered;
            total_lines += file_total;
            if !file_uncovered.is_empty() {
                file_uncovered.sort_unstable();
                file_uncovered.dedup();
                uncovered_files.push(PatchFileUncovered {
                    path: repo_path.clone(),
                    uncovered_lines: file_uncovered,
                    lines_covered: file_covered,
                    lines_total: file_total,
                });
            }
        }
    }

    if total_lines == 0 {
        return None;
    }

    // Worst-covered files first (most uncovered changed lines first)
    uncovered_files.sort_by(|a, b| {
        b.uncovered_lines
            .len()
            .cmp(&a.uncovered_lines.len())
            .then_with(|| a.path.cmp(&b.path))
    });

    Some(PatchCoverage {
        lines_covered: total_covered,
        lines_total: total_lines,
        line_rate: total_covered as f64 / total_lines as f64,
        uncovered_files,
    })
}

fn normalize(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

fn match_coverage_file<'a>(
    repo_path: &str,
    coverage_files: &'a [FileCoverage],
    source_root: Option<&str>,
) -> Option<&'a FileCoverage> {
    let norm_repo = normalize(repo_path);
    let stripped_repo = source_root.and_then(|root| {
        norm_repo
            .strip_prefix(&format!("{root}/"))
            .map(str::to_string)
    });

    // 1. Exact match on full repo path or source_root-stripped path
    for f in coverage_files {
        let norm_cov = normalize(&f.path);
        if norm_cov == norm_repo {
            return Some(f);
        }
        if let Some(ref stripped) = stripped_repo
            && norm_cov == *stripped
        {
            return Some(f);
        }
    }

    // 2. Suffix match (e.g. repo has `app/src/main/kotlin/com/foo/Bar.kt` and
    //    JaCoCo/Kover reported `com/foo/Bar.kt`), preferring the longest match.
    let mut best: Option<(&FileCoverage, usize)> = None;
    for f in coverage_files {
        let norm_cov = normalize(&f.path);
        let matched = norm_repo.ends_with(&format!("/{norm_cov}"))
            || norm_cov.ends_with(&format!("/{norm_repo}"));
        if matched {
            let score = norm_cov.len().min(norm_repo.len());
            if best.is_none_or(|(_, best_score)| score > best_score) {
                best = Some((f, score));
            }
        }
    }

    best.map(|(f, _)| f)
}

/// Format sorted line numbers compactly for PR comments (e.g. `[1, 2, 3, 7, 9, 10]` -> `"L1-3, L7, L9-10"`).
pub fn format_line_ranges(lines: &[i32]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut ranges = Vec::new();
    let mut start = lines[0];
    let mut prev = lines[0];

    for &n in &lines[1..] {
        if n == prev + 1 {
            prev = n;
        } else {
            ranges.push(if start == prev {
                format!("L{start}")
            } else {
                format!("L{start}-{prev}")
            });
            start = n;
            prev = n;
        }
    }
    ranges.push(if start == prev {
        format!("L{start}")
    } else {
        format!("L{start}-{prev}")
    });

    ranges.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::coverage::LineCoverage;

    #[test]
    fn parses_added_lines_across_multiple_hunks() {
        let patch = "\
@@ -10,4 +10,6 @@ fn alpha() {
 context_10
-removed_11
+added_11
+added_12
 context_13
+added_14
@@ -30 +32,2 @@ fn beta() {
-old_30
+new_32
+new_33
\\ No newline at end of file";

        let added = parse_added_lines_from_patch(patch);
        assert_eq!(added, vec![11, 12, 14, 32, 33]);
    }

    #[test]
    fn computes_patch_coverage_with_source_root_and_suffix_matching() {
        let changed = vec![
            ("services/api/src/calc.rs".to_string(), vec![10, 11, 12, 13]),
            (
                "app/src/main/kotlin/com/acme/Foo.kt".to_string(),
                vec![5, 6],
            ),
            ("README.md".to_string(), vec![1, 2]),
        ];

        let cov_files = vec![
            FileCoverage {
                path: "src/calc.rs".into(),
                line_rate: 0.75,
                branch_rate: 0.0,
                lines: vec![
                    LineCoverage {
                        line_number: 10,
                        hit_count: 2,
                    },
                    LineCoverage {
                        line_number: 11,
                        hit_count: 0,
                    },
                    LineCoverage {
                        line_number: 12,
                        hit_count: 0,
                    },
                    // line 13 intentionally absent (non-executable comment/brace)
                ],
                branches_covered: 0,
                branches_total: 0,
                source_content: None,
            },
            FileCoverage {
                path: "com/acme/Foo.kt".into(),
                line_rate: 1.0,
                branch_rate: 0.0,
                lines: vec![
                    LineCoverage {
                        line_number: 5,
                        hit_count: 1,
                    },
                    LineCoverage {
                        line_number: 6,
                        hit_count: 1,
                    },
                ],
                branches_covered: 0,
                branches_total: 0,
                source_content: None,
            },
        ];

        let patch = compute_patch_coverage(&changed, &cov_files, Some("services/api")).unwrap();
        assert_eq!(patch.lines_total, 5); // 3 in calc.rs + 2 in Foo.kt
        assert_eq!(patch.lines_covered, 3); // 1 in calc.rs + 2 in Foo.kt
        assert!((patch.line_rate - 0.6).abs() < 1e-6);
        assert_eq!(patch.uncovered_files.len(), 1);
        assert_eq!(patch.uncovered_files[0].path, "services/api/src/calc.rs");
        assert_eq!(patch.uncovered_files[0].uncovered_lines, vec![11, 12]);
    }

    #[test]
    fn docs_only_pr_returns_none() {
        let changed = vec![("docs/guide.md".to_string(), vec![1, 2, 3])];
        let cov_files = vec![FileCoverage {
            path: "src/lib.rs".into(),
            line_rate: 1.0,
            branch_rate: 0.0,
            lines: vec![LineCoverage {
                line_number: 1,
                hit_count: 1,
            }],
            branches_covered: 0,
            branches_total: 0,
            source_content: None,
        }];
        assert!(compute_patch_coverage(&changed, &cov_files, None).is_none());
    }

    #[test]
    fn formats_compact_line_ranges() {
        assert_eq!(format_line_ranges(&[1, 2, 3, 7, 9, 10]), "L1-3, L7, L9-10");
        assert_eq!(format_line_ranges(&[42]), "L42");
        assert_eq!(format_line_ranges(&[]), "");
    }
}
