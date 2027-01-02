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
    // (next_new_line, old_lines_remaining, new_lines_remaining)
    let mut hunk: Option<(i32, usize, usize)> = None;

    for raw_line in patch.lines() {
        if raw_line.starts_with("diff --git ") {
            hunk = None;
            continue;
        }
        if let Some((start, old_cnt, new_cnt)) = parse_hunk_header(raw_line) {
            hunk = if old_cnt == 0 && new_cnt == 0 {
                None
            } else {
                Some((start, old_cnt, new_cnt))
            };
            continue;
        }

        let Some((line_no, old_rem, new_rem)) = hunk else {
            continue;
        };

        // Inside an active hunk, file headers (`--- a/...`, `+++ b/...`) never
        // appear; a line starting with `+++` or `---` is a real added `++...`
        // or deleted `--...` source line (e.g. `++i;`, `-- SQL comment`, YAML `---`).
        let (next_line, next_old, next_new) = if raw_line.starts_with('+') {
            if line_no > 0 {
                added.insert(line_no);
            }
            (line_no.checked_add(1), old_rem, new_rem.saturating_sub(1))
        } else if raw_line.starts_with('-') {
            // Deletion from old file does not advance the new-file line counter.
            (Some(line_no), old_rem.saturating_sub(1), new_rem)
        } else if raw_line.starts_with('\\') {
            // "\ No newline at end of file" does not advance line numbers or counts.
            (Some(line_no), old_rem, new_rem)
        } else {
            // Context line (starts with space or empty context line) advances both.
            (
                line_no.checked_add(1),
                old_rem.saturating_sub(1),
                new_rem.saturating_sub(1),
            )
        };

        hunk = match next_line {
            Some(nl) if next_old > 0 || next_new > 0 => Some((nl, next_old, next_new)),
            _ => None,
        };
    }

    added.into_iter().collect()
}

/// Parse `@@ -old_start[,old_count] +new_start[,new_count] @@ ...` into
/// `(new_start, old_count, new_count)` (defaulting omitted counts to `1` per
/// the unified diff specification).
fn parse_hunk_header(line: &str) -> Option<(i32, usize, usize)> {
    let rest = line.strip_prefix("@@ ")?;
    let header_end = rest.find(" @@")?;
    let header = &rest[..header_end];
    let mut parts = header.split_whitespace();
    let minus_part = parts.next()?.strip_prefix('-')?;
    let plus_part = parts.next()?.strip_prefix('+')?;

    let old_count = match minus_part.split_once(',') {
        Some((_, c)) => c.parse::<usize>().ok()?,
        None => 1,
    };
    let (new_start_str, new_count) = match plus_part.split_once(',') {
        Some((s, c)) => (s, c.parse::<usize>().ok()?),
        None => (plus_part, 1),
    };
    let new_start = new_start_str.parse::<i32>().ok()?;
    Some((new_start, old_count, new_count))
}

/// Pre-indexed coverage file lookup table so PR patch intersection runs in
/// O(changed_files + coverage_files) instead of O(changed_files * coverage_files).
struct CoverageFileIndex<'a> {
    exact: HashMap<String, &'a FileCoverage>,
    by_filename: HashMap<String, Vec<(String, &'a FileCoverage)>>,
}

impl<'a> CoverageFileIndex<'a> {
    fn build(coverage_files: &'a [FileCoverage]) -> Self {
        let mut exact = HashMap::with_capacity(coverage_files.len());
        let mut by_filename: HashMap<String, Vec<(String, &'a FileCoverage)>> =
            HashMap::with_capacity(coverage_files.len());
        for f in coverage_files {
            let norm = normalize(&f.path);
            if norm.is_empty() {
                continue;
            }
            exact.entry(norm.clone()).or_insert(f);
            let fname = norm.rsplit('/').next().unwrap_or(&norm).to_string();
            by_filename.entry(fname).or_default().push((norm, f));
        }
        Self { exact, by_filename }
    }

    fn find(&self, repo_path: &str, source_root: Option<&str>) -> Option<&'a FileCoverage> {
        let norm_repo = normalize(repo_path);
        if norm_repo.is_empty() {
            return None;
        }

        // 1. Exact match on full repo path or source_root-stripped path.
        if let Some(&f) = self.exact.get(&norm_repo) {
            return Some(f);
        }
        if let Some(root) = source_root
            && let Some(rest) = norm_repo.strip_prefix(root)
            && let Some(stripped) = rest.strip_prefix('/')
            && let Some(&f) = self.exact.get(stripped)
        {
            return Some(f);
        }

        // 2. Suffix match restricted to files sharing the same basename,
        //    preferring the longest path-boundary match (deterministic tie-break).
        let fname = norm_repo.rsplit('/').next().unwrap_or(&norm_repo);
        let candidates = self.by_filename.get(fname)?;
        let mut best: Option<(&FileCoverage, usize, &str)> = None;
        for (norm_cov, f) in candidates {
            if has_path_suffix(&norm_repo, norm_cov) || has_path_suffix(norm_cov, &norm_repo) {
                let score = norm_cov.len().min(norm_repo.len());
                let better = match best {
                    None => true,
                    Some((_, best_score, best_path)) => {
                        score > best_score || (score == best_score && norm_cov.as_str() < best_path)
                    }
                };
                if better {
                    best = Some((f, score, norm_cov.as_str()));
                }
            }
        }
        best.map(|(f, _, _)| f)
    }
}

/// Returns true if `haystack` ends with `/{needle}` without allocating.
fn has_path_suffix(haystack: &str, needle: &str) -> bool {
    if haystack.len() <= needle.len() || !haystack.ends_with(needle) {
        return false;
    }
    haystack.as_bytes()[haystack.len() - needle.len() - 1] == b'/'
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
        .map(|r| {
            let unified = r.trim().replace('\\', "/");
            let mut s = unified.as_str();
            while let Some(rest) = s.strip_prefix("./").or_else(|| s.strip_prefix('/')) {
                s = rest;
            }
            s.trim_end_matches('/').to_string()
        })
        .filter(|r| !r.is_empty() && r != ".");

    let index = CoverageFileIndex::build(coverage_files);

    let mut total_covered: usize = 0;
    let mut total_lines: usize = 0;
    let mut uncovered_files: Vec<PatchFileUncovered> = Vec::new();

    for (repo_path, changed_lines) in changed_files {
        if changed_lines.is_empty() {
            continue;
        }
        let Some(cov_file) = index.find(repo_path, normalized_root.as_deref()) else {
            continue;
        };

        let line_hits: HashMap<i32, i64> = cov_file
            .lines
            .iter()
            .map(|l| (l.line_number, l.hit_count))
            .collect();

        // Deduplicate changed_lines so callers passing unsorted or repeated
        // line numbers never double-count lines_total or lines_covered.
        let mut unique_lines: Vec<i32> = changed_lines.clone();
        unique_lines.sort_unstable();
        unique_lines.dedup();

        let mut file_covered: usize = 0;
        let mut file_total: usize = 0;
        let mut file_uncovered: Vec<i32> = Vec::new();

        for line_no in unique_lines {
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
    let replaced = path.trim().replace('\\', "/");
    let mut slice = replaced.as_str();
    loop {
        if let Some(rest) = slice.strip_prefix('/') {
            slice = rest;
        } else if let Some(rest) = slice.strip_prefix("./") {
            slice = rest;
        } else {
            break;
        }
    }
    slice.to_string()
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
        if prev.checked_add(1) == Some(n) {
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
