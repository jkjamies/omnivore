use crate::model::coverage::{
    CoverageSnapshot, CoverageSummary, FileCoverage, LineCoverage, MAX_LINE_NUMBER, OmnivoreReport,
    ProjectInfo, source, target,
};
use crate::parsers::{IngestMeta, MAX_TOTAL_LINES, ParseError, normalize_report_path};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

/// Metadata not present in lcov format — must be supplied externally.
pub type LcovMeta = IngestMeta;

/// Cap total `BRDA:` branch records per report to prevent memory amplification.
const MAX_TOTAL_BRANCHES: usize = MAX_TOTAL_LINES * 4;

/// Parse an lcov-format coverage report.
///
/// Merges repeated `SF:` sections and duplicate `DA:` lines for the same file
/// (common in combined test-suite lcov traces) so files and lines are never
/// double-counted.
pub fn parse(
    input: &str,
    meta: &LcovMeta,
) -> Result<(OmnivoreReport, CoverageSnapshot), ParseError> {
    struct FileAccum {
        lines: BTreeMap<i32, i64>,
        /// Branch hits keyed by `(line, block, branch)` when `BRDA:` records are
        /// present, so merging duplicate `SF:` blocks unions branch hits cleanly.
        brda: BTreeMap<(i32, String, String), i64>,
        /// Fallback `BRF`/`BRH` totals for blocks that omit `BRDA:`.
        summary_brf: i64,
        summary_brh: i64,
    }

    let mut by_path: BTreeMap<String, FileAccum> = BTreeMap::new();
    let mut current_path: Option<String> = None;
    let mut block_has_brda = false;
    let mut block_brf: i64 = 0;
    let mut block_brh: i64 = 0;
    let mut total_line_records: usize = 0;
    let mut total_branch_records: usize = 0;

    let flush_block = |path_opt: &mut Option<String>,
                       by_path: &mut BTreeMap<String, FileAccum>,
                       has_brda: &mut bool,
                       brf: &mut i64,
                       brh: &mut i64| {
        if let Some(path) = path_opt.take()
            && !*has_brda
            && *brf > 0
            && let Some(acc) = by_path.get_mut(&path)
        {
            let clamped_brh = (*brh).min(*brf);
            acc.summary_brf = acc.summary_brf.max(*brf);
            acc.summary_brh = acc.summary_brh.max(clamped_brh).min(acc.summary_brf);
        }
        *has_brda = false;
        *brf = 0;
        *brh = 0;
    };

    for (line_num, raw_line) in input.lines().enumerate() {
        let line = raw_line.trim_start_matches('\u{feff}').trim();
        if line.is_empty() || line.starts_with("TN:") {
            continue;
        }

        if let Some(path) = line.strip_prefix("SF:") {
            // Always flush and reset per-block branch state on SF:, even if
            // stray BRDA/BRF/BRH lines appeared outside an active SF block.
            flush_block(
                &mut current_path,
                &mut by_path,
                &mut block_has_brda,
                &mut block_brf,
                &mut block_brh,
            );
            let path_str = normalize_report_path(path);
            if path_str.is_empty() {
                continue;
            }
            by_path
                .entry(path_str.clone())
                .or_insert_with(|| FileAccum {
                    lines: BTreeMap::new(),
                    brda: BTreeMap::new(),
                    summary_brf: 0,
                    summary_brh: 0,
                });
            current_path = Some(path_str);
            continue;
        }

        if let Some(rest) = line.strip_prefix("DA:") {
            let mut parts = rest.splitn(3, ',');
            let (Some(ln_str), Some(hit_str)) = (parts.next(), parts.next()) else {
                return Err(ParseError::Lcov(format!(
                    "Invalid DA record at line {}",
                    line_num + 1
                )));
            };
            let line_number: i32 = ln_str.parse().map_err(|_| {
                ParseError::Lcov(format!("Bad line number in DA at line {}", line_num + 1))
            })?;
            let hit_count: i64 = hit_str.parse().map_err(|_| {
                ParseError::Lcov(format!("Bad hit count in DA at line {}", line_num + 1))
            })?;
            if !(1..=MAX_LINE_NUMBER).contains(&line_number) {
                continue;
            }
            if let Some(ref path) = current_path
                && let Some(acc) = by_path.get_mut(path)
            {
                match acc.lines.entry(line_number) {
                    Entry::Vacant(v) => {
                        total_line_records += 1;
                        if total_line_records > MAX_TOTAL_LINES {
                            return Err(ParseError::Lcov(format!(
                                "Report exceeds maximum of {MAX_TOTAL_LINES} covered lines"
                            )));
                        }
                        v.insert(hit_count.max(0));
                    }
                    Entry::Occupied(mut o) => {
                        let slot = o.get_mut();
                        *slot = slot.saturating_add(hit_count.max(0));
                    }
                }
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("BRDA:") {
            let Some(ref path) = current_path else {
                continue;
            };
            let mut parts = rest.splitn(4, ',');
            if let (Some(ln_s), Some(block_s), Some(branch_s), Some(taken_s)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
                && let Ok(br_line) = ln_s.parse::<i32>()
            {
                if !(1..=MAX_LINE_NUMBER).contains(&br_line) {
                    continue;
                }
                block_has_brda = true;
                let taken = if taken_s == "-" {
                    0
                } else {
                    taken_s.parse::<i64>().unwrap_or(0).max(0)
                };
                if let Some(acc) = by_path.get_mut(path) {
                    let key = (br_line, block_s.to_string(), branch_s.to_string());
                    match acc.brda.entry(key) {
                        Entry::Vacant(v) => {
                            total_branch_records += 1;
                            if total_branch_records > MAX_TOTAL_BRANCHES {
                                return Err(ParseError::Lcov(format!(
                                    "Report exceeds maximum of {MAX_TOTAL_BRANCHES} branch records"
                                )));
                            }
                            v.insert(taken);
                        }
                        Entry::Occupied(mut o) => {
                            let slot = o.get_mut();
                            *slot = slot.saturating_add(taken);
                        }
                    }
                }
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("BRF:") {
            if current_path.is_some()
                && let Ok(n) = rest.parse::<i64>()
            {
                block_brf = n.max(0);
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("BRH:") {
            if current_path.is_some()
                && let Ok(n) = rest.parse::<i64>()
            {
                block_brh = n.max(0);
            }
            continue;
        }

        if line == "end_of_record" {
            flush_block(
                &mut current_path,
                &mut by_path,
                &mut block_has_brda,
                &mut block_brf,
                &mut block_brh,
            );
            continue;
        }
    }

    flush_block(
        &mut current_path,
        &mut by_path,
        &mut block_has_brda,
        &mut block_brf,
        &mut block_brh,
    );

    if by_path.is_empty() {
        return Err(ParseError::Lcov(
            "No source files found in lcov data".into(),
        ));
    }

    let mut files: Vec<FileCoverage> = Vec::with_capacity(by_path.len());
    let mut lines_covered: i64 = 0;
    let mut lines_total: i64 = 0;
    let mut total_branches_found: i64 = 0;
    let mut total_branches_hit: i64 = 0;

    for (path, acc) in by_path {
        let lines: Vec<LineCoverage> = acc
            .lines
            .into_iter()
            .map(|(line_number, hit_count)| LineCoverage {
                line_number,
                hit_count,
            })
            .collect();
        let file_lines_total = lines.len() as i64;
        let file_lines_hit = lines.iter().filter(|l| l.hit_count > 0).count() as i64;
        let line_rate = crate::parsers::safe_ratio(file_lines_hit, file_lines_total);

        let (file_brf, file_brh) = if !acc.brda.is_empty() {
            let total = acc.brda.len() as i64;
            let hit = acc.brda.values().filter(|&&v| v > 0).count() as i64;
            (total, hit)
        } else {
            (acc.summary_brf, acc.summary_brh.min(acc.summary_brf))
        };
        let branch_rate = crate::parsers::safe_ratio(file_brh, file_brf);

        lines_total = lines_total.saturating_add(file_lines_total);
        lines_covered = lines_covered.saturating_add(file_lines_hit);
        total_branches_found = total_branches_found.saturating_add(file_brf);
        total_branches_hit = total_branches_hit.saturating_add(file_brh);

        files.push(FileCoverage {
            path,
            line_rate,
            branch_rate,
            lines,
            branches_covered: file_brh,
            branches_total: file_brf,
            source_content: None,
        });
    }

    let line_rate = crate::parsers::safe_ratio(lines_covered, lines_total);
    let branch_rate = crate::parsers::safe_ratio(total_branches_hit, total_branches_found);

    let project_id = meta
        .project_id
        .clone()
        .unwrap_or_else(|| "lcov-project".into());
    let project_name = meta
        .project_name
        .clone()
        .unwrap_or_else(|| "lcov import".into());
    let target_name = meta.target.clone().unwrap_or_else(|| target::LCOV.into());

    let mut report = OmnivoreReport {
        version: "0.1.0".into(),
        format: "lcov".into(),
        project: ProjectInfo {
            id: project_id,
            name: project_name,
            commit_sha: meta.commit_sha.clone(),
            branch: meta.branch.clone(),
            target: target_name,
            source: Some(source::LCOV.into()),
        },
        coverage: CoverageSummary {
            line_rate,
            branch_rate,
            lines_covered,
            lines_total,
            branches_covered: total_branches_hit,
            branches_total: total_branches_found,
        },
        files,
    };

    let snapshot = CoverageSnapshot::from_report(&mut report, Some(source::LCOV));
    Ok((report, snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_LCOV: &str = "\
TN:test-suite
SF:src/main.rs
DA:1,1
DA:2,1
DA:3,0
DA:5,1
BRDA:2,0,0,1
BRDA:2,0,1,0
BRF:2
BRH:1
LF:4
LH:3
end_of_record
SF:src/lib.rs
DA:1,1
DA:2,0
LF:2
LH:1
end_of_record
";

    #[test]
    fn parse_lcov_basic() {
        let meta = LcovMeta {
            project_id: Some("my-project".into()),
            project_name: Some("My Project".into()),
            commit_sha: Some("abc123".into()),
            branch: Some("main".into()),
            target: None,
        };
        let (report, snapshot) = parse(SAMPLE_LCOV, &meta).unwrap();

        assert_eq!(report.format, "lcov");
        assert_eq!(report.project.id, "my-project");
        assert_eq!(report.files.len(), 2);

        let main_rs = report
            .files
            .iter()
            .find(|f| f.path == "src/main.rs")
            .unwrap();
        assert_eq!(main_rs.lines.len(), 4);
        assert!((main_rs.line_rate - 0.75).abs() < 0.01);
        assert!((main_rs.branch_rate - 0.5).abs() < 0.01);

        let lib_rs = report
            .files
            .iter()
            .find(|f| f.path == "src/lib.rs")
            .unwrap();
        assert_eq!(lib_rs.lines.len(), 2);
        assert!((lib_rs.line_rate - 0.5).abs() < 0.01);

        // Aggregate: 4/6 lines covered
        assert_eq!(snapshot.lines_covered, 4);
        assert_eq!(snapshot.lines_total, 6);
        assert_eq!(snapshot.branches_covered, 1);
        assert_eq!(snapshot.branches_total, 2);
        assert_eq!(snapshot.file_count, 2);
    }

    #[test]
    fn merges_duplicate_sf_blocks_without_double_counting() {
        let lcov = "\
TN:unit
SF:src/app.ts
DA:1,1
DA:2,0
BRDA:2,0,0,1
BRDA:2,0,1,0
end_of_record
TN:integration
SF:src/app.ts
DA:1,2
DA:2,1
BRDA:2,0,0,0
BRDA:2,0,1,1
end_of_record
";
        let (report, snapshot) = parse(lcov, &LcovMeta::default()).unwrap();
        assert_eq!(report.files.len(), 1);
        assert_eq!(snapshot.lines_total, 2);
        assert_eq!(snapshot.lines_covered, 2);
        assert_eq!(snapshot.branches_total, 2);
        assert_eq!(snapshot.branches_covered, 2);
        assert_eq!(report.files[0].lines[0].hit_count, 3);
    }

    #[test]
    fn parse_lcov_empty_fails() {
        let meta = LcovMeta::default();
        let result = parse("", &meta);
        assert!(result.is_err());
    }

    #[test]
    fn parse_lcov_defaults_project_info() {
        let lcov = "SF:foo.go\nDA:1,1\nend_of_record\n";
        let meta = LcovMeta::default();
        let (report, _) = parse(lcov, &meta).unwrap();
        assert_eq!(report.project.id, "lcov-project");
        assert_eq!(report.project.name, "lcov import");
    }
}
