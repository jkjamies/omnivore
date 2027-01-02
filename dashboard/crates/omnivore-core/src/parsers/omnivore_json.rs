use crate::model::coverage::{
    CoverageSnapshot, FileCoverage, LineCoverage, MAX_LINE_NUMBER, OmnivoreReport,
};
use crate::parsers::{MAX_TOTAL_LINES, ParseError, normalize_report_path, safe_ratio};
use std::collections::BTreeMap;

/// Parse an Omnivore JSON report and convert it to a storable CoverageSnapshot.
///
/// Provenance comes from the report's own `project.source` (falling back to the
/// Omnivore agent), so native reports keep their declared source.
pub fn parse(json: &str) -> Result<(OmnivoreReport, CoverageSnapshot), ParseError> {
    parse_with_target(json, None)
}

pub fn parse_with_target(
    json: &str,
    target_override: Option<&str>,
) -> Result<(OmnivoreReport, CoverageSnapshot), ParseError> {
    let json = json.trim_start_matches('\u{feff}');
    let mut report: OmnivoreReport = serde_json::from_str(json)?;
    if let Some(t) = target_override {
        report.project.target = t.to_string();
    }

    let raw_total_lines: usize = report
        .files
        .iter()
        .fold(0usize, |acc, f| acc.saturating_add(f.lines.len()));
    if raw_total_lines > MAX_TOTAL_LINES {
        return Err(ParseError::Omnivore(format!(
            "Report exceeds maximum of {MAX_TOTAL_LINES} covered lines"
        )));
    }

    deduplicate_files_and_lines(&mut report);

    let snapshot = CoverageSnapshot::from_report(&mut report, None);
    Ok((report, snapshot))
}

/// Deduplicate repeated `line_number` entries within a file, sort out-of-order
/// lines, drop implausible line numbers, and merge duplicate normalized file
/// paths so hotspot counts and covered/uncovered totals are never corrupted by
/// repeated or forged records. Preserves declared rates on clean files that had
/// no duplicates or implausible line numbers.
fn deduplicate_files_and_lines(report: &mut OmnivoreReport) {
    let mut merged: BTreeMap<String, FileCoverage> = BTreeMap::new();
    let mut any_merged_or_deduped = false;
    let mut any_dropped_implausible = false;

    for mut file in std::mem::take(&mut report.files) {
        let norm_path = normalize_report_path(&file.path);
        if norm_path.is_empty() {
            any_merged_or_deduped = true;
            continue;
        }
        file.path = norm_path.clone();

        let mut line_map: BTreeMap<i32, i64> = BTreeMap::new();
        let mut had_dup_lines = false;
        let mut had_dropped_implausible = false;
        let mut had_out_of_order = false;
        let mut prev_line: Option<i32> = None;

        for l in &file.lines {
            if !(1..=MAX_LINE_NUMBER).contains(&l.line_number) {
                had_dropped_implausible = true;
                continue;
            }
            if let Some(prev) = prev_line
                && l.line_number < prev
            {
                had_out_of_order = true;
            }
            prev_line = Some(l.line_number);
            let hits = l.hit_count.max(0);
            if let Some(existing) = line_map.get_mut(&l.line_number) {
                *existing = existing.saturating_add(hits);
                had_dup_lines = true;
            } else {
                line_map.insert(l.line_number, hits);
            }
        }
        if had_dropped_implausible {
            any_dropped_implausible = true;
        }
        if had_dup_lines || had_dropped_implausible || had_out_of_order {
            file.lines = line_map
                .into_iter()
                .map(|(line_number, hit_count)| LineCoverage {
                    line_number,
                    hit_count,
                })
                .collect();
            if had_dup_lines || had_dropped_implausible {
                any_merged_or_deduped = true;
                let covered = file.lines.iter().filter(|l| l.hit_count > 0).count() as i64;
                file.line_rate = safe_ratio(covered, file.lines.len() as i64);
            }
        }

        if let Some(existing) = merged.get_mut(&norm_path) {
            any_merged_or_deduped = true;
            let mut combined: BTreeMap<i32, i64> = BTreeMap::new();
            for l in existing.lines.iter().chain(file.lines.iter()) {
                let entry = combined.entry(l.line_number).or_insert(0);
                *entry = entry.saturating_add(l.hit_count.max(0));
            }
            existing.lines = combined
                .into_iter()
                .map(|(line_number, hit_count)| LineCoverage {
                    line_number,
                    hit_count,
                })
                .collect();
            let covered = existing.lines.iter().filter(|l| l.hit_count > 0).count() as i64;
            existing.line_rate = safe_ratio(covered, existing.lines.len() as i64);
            // Use `max` rather than summing when merging duplicate path entries
            // (consistent with lcov/cobertura/python) so shared branches are not
            // double-counted across merged runs.
            let bt_a = existing.branches_total.max(0);
            let bc_a = existing.branches_covered.clamp(0, bt_a);
            let bt_b = file.branches_total.max(0);
            let bc_b = file.branches_covered.clamp(0, bt_b);
            existing.branches_total = bt_a.max(bt_b);
            existing.branches_covered = bc_a.max(bc_b).min(existing.branches_total);
            if existing.branches_total > 0 {
                existing.branch_rate =
                    safe_ratio(existing.branches_covered, existing.branches_total);
            }
            if existing.source_content.is_none() {
                existing.source_content = file.source_content;
            }
        } else {
            merged.insert(norm_path, file);
        }
    }

    report.files = merged.into_values().collect();

    // If implausible line numbers were dropped, the report's summary cannot be
    // trusted — always recompute totals (including zeroing forged summaries).
    // If duplicate files/lines were merged without implausible lines, recompute
    // report totals only when all surviving files carry line records so
    // summary-only files aren't silently zeroed out.
    let all_files_have_lines =
        !report.files.is_empty() && report.files.iter().all(|f| !f.lines.is_empty());
    if any_dropped_implausible || (any_merged_or_deduped && all_files_have_lines) {
        let total_lines: i64 = report
            .files
            .iter()
            .fold(0i64, |acc, f| acc.saturating_add(f.lines.len() as i64));
        let covered_lines: i64 = report.files.iter().fold(0i64, |acc, f| {
            acc.saturating_add(f.lines.iter().filter(|l| l.hit_count > 0).count() as i64)
        });
        report.coverage.lines_total = total_lines;
        report.coverage.lines_covered = covered_lines;
        report.coverage.line_rate = safe_ratio(covered_lines, total_lines);

        if let Some((bc, bt)) = FileCoverage::branch_totals(&report.files) {
            report.coverage.branches_covered = bc;
            report.coverage.branches_total = bt;
            report.coverage.branch_rate = safe_ratio(bc, bt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_REPORT: &str = r#"{
        "version": "0.1.0",
        "format": "omnivore",
        "project": {
            "id": "test-project",
            "name": "Test Project",
            "commitSha": "abc123",
            "branch": "main",
            "target": "JVM_UNIT"
        },
        "coverage": {
            "lineRate": 0.78,
            "branchRate": 0.71,
            "linesCovered": 106,
            "linesTotal": 136,
            "branchesCovered": 34,
            "branchesTotal": 48
        },
        "files": [
            {
                "path": "com/example/Foo.kt",
                "lineRate": 0.86,
                "branchRate": 0.89,
                "lines": [
                    {"lineNumber": 10, "hitCount": 1},
                    {"lineNumber": 12, "hitCount": 0}
                ]
            }
        ]
    }"#;

    #[test]
    fn parse_omnivore_json() {
        let (report, snapshot) = parse(SAMPLE_REPORT).unwrap();
        assert_eq!(report.project.id, "test-project");
        assert_eq!(report.project.name, "Test Project");
        assert_eq!(report.coverage.lines_covered, 106);
        assert_eq!(report.files.len(), 1);

        assert_eq!(snapshot.project_id, "test-project");
        assert_eq!(snapshot.line_rate, 0.78);
        assert_eq!(snapshot.file_count, 1);
        assert!(snapshot.commit_sha.as_deref() == Some("abc123"));
    }

    #[test]
    fn empty_source_falls_back_to_agent() {
        // A wire report with an explicit empty "source" must not persist "" —
        // it falls back to the Omnivore agent.
        let json = r#"{
            "version": "0.1.0", "format": "omnivore",
            "project": {"id": "p", "name": "P", "target": "JVM_UNIT", "source": ""},
            "coverage": {"lineRate": 1.0, "branchRate": 1.0, "linesCovered": 1, "linesTotal": 1, "branchesCovered": 0, "branchesTotal": 0},
            "files": []
        }"#;
        let (_, snapshot) = parse(json).unwrap();
        assert_eq!(snapshot.source, "omnivore-agent");
    }
}
