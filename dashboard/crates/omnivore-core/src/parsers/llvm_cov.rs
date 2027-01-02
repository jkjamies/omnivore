use crate::model::coverage::{
    CoverageSnapshot, CoverageSummary, FileCoverage, LineCoverage, MAX_LINE_NUMBER, OmnivoreReport,
    ProjectInfo, source, target,
};
use crate::parsers::{IngestMeta, ParseError, safe_ratio};
use serde::Deserialize;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use std::collections::BTreeMap;
use std::fmt;

/// Ceiling on the total number of expanded lines across one llvm-cov export.
///
/// Just like Go coverprofile, llvm-cov segments mark region transitions and
/// expand across interior lines — a tiny JSON payload with 100 files each
/// spanning `1..=2_000_000` would otherwise allocate 200M map entries.
const MAX_TOTAL_LINES: usize = 2_000_000;

/// Metadata not present in llvm-cov export — must be supplied externally.
pub type LlvmCovMeta = IngestMeta;

// --- llvm-cov export JSON schema (subset we care about) ---

#[derive(Deserialize)]
struct LlvmCovExport {
    data: Vec<LlvmCovData>,
    #[serde(rename = "type")]
    _type: Option<String>,
    #[allow(dead_code)]
    version: Option<String>,
}

#[derive(Deserialize)]
struct LlvmCovData {
    files: Vec<LlvmCovFile>,
    totals: Option<LlvmCovTotals>,
}

#[derive(Deserialize)]
struct LlvmCovFile {
    filename: String,
    segments: Vec<LlvmSegment>,
    summary: Option<LlvmCovTotals>,
}

#[derive(Deserialize)]
struct LlvmCovTotals {
    lines: Option<LlvmCovMetric>,
    branches: Option<LlvmCovMetric>,
}

#[derive(Deserialize)]
struct LlvmCovMetric {
    count: i64,
    covered: i64,
}

/// Zero-allocation deserialized representation of an llvm-cov segment tuple
/// `[line, column, count, has_count, is_region_entry, is_gap_region?]`.
#[derive(Debug, Clone, Copy)]
struct LlvmSegment {
    line: i64,
    col: i64,
    count: i64,
    has_count: bool,
    is_gap: bool,
    valid: bool,
}

/// Helper accepting either JSON boolean or integer (`0`/`1`) for llvm-cov flags.
struct BoolOrInt(bool);

impl<'de> Deserialize<'de> for BoolOrInt {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BoolOrIntVisitor;
        impl<'de> Visitor<'de> for BoolOrIntVisitor {
            type Value = BoolOrInt;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a boolean or integer")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(BoolOrInt(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(BoolOrInt(v != 0))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(BoolOrInt(v != 0))
            }
        }
        deserializer.deserialize_any(BoolOrIntVisitor)
    }
}

impl<'de> Deserialize<'de> for LlvmSegment {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SegVisitor;

        impl<'de> Visitor<'de> for SegVisitor {
            type Value = LlvmSegment;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an llvm-cov segment array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let Some(line) = seq.next_element::<i64>()? else {
                    return Ok(LlvmSegment::invalid());
                };
                let Some(col) = seq.next_element::<i64>()? else {
                    return Ok(LlvmSegment::invalid());
                };
                let Some(count) = seq.next_element::<i64>()? else {
                    return Ok(LlvmSegment::invalid());
                };
                let Some(has_count) = seq.next_element::<BoolOrInt>()? else {
                    return Ok(LlvmSegment::invalid());
                };
                // Element 4: is_region_entry (ignored)
                let _ = seq.next_element::<de::IgnoredAny>()?;
                // Element 5 (optional): is_gap_region
                let is_gap = seq
                    .next_element::<BoolOrInt>()?
                    .map(|b| b.0)
                    .unwrap_or(false);
                // Drain any trailing elements from future llvm-cov schema versions.
                while seq.next_element::<de::IgnoredAny>()?.is_some() {}

                Ok(LlvmSegment {
                    line,
                    col,
                    count: count.max(0),
                    has_count: has_count.0,
                    is_gap,
                    valid: true,
                })
            }
        }

        deserializer.deserialize_seq(SegVisitor)
    }
}

impl LlvmSegment {
    const fn invalid() -> Self {
        Self {
            line: 0,
            col: 1,
            count: 0,
            has_count: false,
            is_gap: false,
            valid: false,
        }
    }
}

/// Parse an llvm-cov export JSON report.
///
/// Expected format: `llvm-cov export -format=text` JSON output, which has
/// `{ "type": "llvm.coverage.json.export", "version": "...", "data": [...] }`.
///
/// Merges files across all `export.data` entries (multi-binary exports) and
/// expands region-transition segments `[line, col, count, has_count,
/// is_region_entry, is_gap_region]` across multi-line blocks so every interior
/// executable line receives its active execution count.
pub fn parse(
    json: &str,
    meta: &LlvmCovMeta,
) -> Result<(OmnivoreReport, CoverageSnapshot), ParseError> {
    let export: LlvmCovExport = serde_json::from_str(json)?;

    if export.data.is_empty() {
        return Err(ParseError::LlvmCov("No data entries in export".into()));
    }

    struct FileAccum {
        lines: BTreeMap<i32, i64>,
        branches_covered: i64,
        branches_total: i64,
    }

    let mut by_path: BTreeMap<String, FileAccum> = BTreeMap::new();
    let mut has_totals = false;
    let mut totals_lines_covered: i64 = 0;
    let mut totals_lines_total: i64 = 0;
    let mut totals_branches_covered: i64 = 0;
    let mut totals_branches_total: i64 = 0;
    let mut total_expanded: usize = 0;

    for data in &export.data {
        if export.data.len() == 1
            && let Some(totals) = &data.totals
        {
            has_totals = true;
            if let Some(l) = &totals.lines {
                let lt = l.count.max(0);
                totals_lines_total = totals_lines_total.saturating_add(lt);
                totals_lines_covered = totals_lines_covered.saturating_add(l.covered.clamp(0, lt));
            }
            if let Some(b) = &totals.branches {
                let bt = b.count.max(0);
                totals_branches_total = totals_branches_total.saturating_add(bt);
                totals_branches_covered =
                    totals_branches_covered.saturating_add(b.covered.clamp(0, bt));
            }
        }

        for file in &data.files {
            let line_map = segments_to_line_map(&file.segments, &mut total_expanded)?;
            if line_map.is_empty() {
                continue;
            }
            let file_branches = file.summary.as_ref().and_then(|s| s.branches.as_ref());
            let entry = by_path
                .entry(file.filename.clone())
                .or_insert_with(|| FileAccum {
                    lines: BTreeMap::new(),
                    branches_covered: 0,
                    branches_total: 0,
                });
            for (ln, count) in line_map {
                let slot = entry.lines.entry(ln).or_insert(0);
                *slot = (*slot).max(count);
            }
            if let Some(b) = file_branches {
                let bt = b.count.max(0);
                let bc = b.covered.clamp(0, bt);
                entry.branches_covered = entry.branches_covered.max(bc);
                entry.branches_total = entry.branches_total.max(bt);
            }
        }
    }

    let mut files: Vec<FileCoverage> = Vec::with_capacity(by_path.len());
    for (path, acc) in by_path {
        let lines: Vec<LineCoverage> = acc
            .lines
            .into_iter()
            .map(|(line_number, hit_count)| LineCoverage {
                line_number,
                hit_count,
            })
            .collect();
        let total = lines.len() as i64;
        let covered = lines.iter().filter(|l| l.hit_count > 0).count() as i64;
        let line_rate = safe_ratio(covered, total);
        let branch_rate = safe_ratio(acc.branches_covered, acc.branches_total);
        files.push(FileCoverage {
            path,
            line_rate,
            branch_rate,
            lines,
            branches_covered: acc.branches_covered,
            branches_total: acc.branches_total,
            source_content: None,
        });
    }

    if files.is_empty() {
        return Err(ParseError::LlvmCov("No files with coverage data".into()));
    }

    // Use export-level totals when a single data entry provides them; when
    // multiple data entries were merged (overlapping files), derive from the
    // deduplicated file map so shared files are not double-counted.
    let (lines_covered, lines_total, branches_covered, branches_total) =
        if has_totals && export.data.len() == 1 {
            (
                totals_lines_covered,
                totals_lines_total,
                totals_branches_covered,
                totals_branches_total,
            )
        } else {
            let lc: i64 = files
                .iter()
                .map(|f| f.lines.iter().filter(|l| l.hit_count > 0).count() as i64)
                .fold(0i64, i64::saturating_add);
            let lt: i64 = files
                .iter()
                .map(|f| f.lines.len() as i64)
                .fold(0i64, i64::saturating_add);
            let bc: i64 = files
                .iter()
                .map(|f| f.branches_covered)
                .fold(0i64, i64::saturating_add);
            let bt: i64 = files
                .iter()
                .map(|f| f.branches_total)
                .fold(0i64, i64::saturating_add);
            (lc, lt, bc, bt)
        };

    let line_rate = safe_ratio(lines_covered, lines_total);
    let branch_rate = safe_ratio(branches_covered, branches_total);

    let project_id = meta
        .project_id
        .clone()
        .unwrap_or_else(|| "llvm-cov-project".into());
    let project_name = meta
        .project_name
        .clone()
        .unwrap_or_else(|| "llvm-cov import".into());
    let target_name = meta
        .target
        .clone()
        .unwrap_or_else(|| target::RUST_LLVM_COV.into());

    let mut report = OmnivoreReport {
        version: "0.1.0".into(),
        format: "llvm-cov".into(),
        project: ProjectInfo {
            id: project_id,
            name: project_name,
            commit_sha: meta.commit_sha.clone(),
            branch: meta.branch.clone(),
            target: target_name,
            source: Some(source::LLVM_COV.into()),
        },
        coverage: CoverageSummary {
            line_rate,
            branch_rate,
            lines_covered,
            lines_total,
            branches_covered,
            branches_total,
        },
        files,
    };

    let snapshot = CoverageSnapshot::from_report(&mut report, Some(source::LLVM_COV));
    Ok((report, snapshot))
}

/// Convert llvm-cov region-transition segments to per-line coverage.
///
/// Segments are `[line, column, count, has_count, is_region_entry, is_gap_region?]`.
/// Each segment marks where execution count *changes*; lines strictly between
/// two segments inherit the active segment's count when `has_count && !is_gap`.
fn segments_to_line_map(
    segments: &[LlvmSegment],
    total_expanded: &mut usize,
) -> Result<BTreeMap<i32, i64>, ParseError> {
    let mut line_counts: BTreeMap<i32, i64> = BTreeMap::new();
    let mut active: Option<(i32, i64)> = None; // (last_line, count)

    for seg in segments {
        if !seg.valid {
            continue;
        }
        if !(1..=MAX_LINE_NUMBER as i64).contains(&seg.line) {
            active = None;
            continue;
        }
        let line = seg.line as i32;
        let col = seg.col;
        let count = seg.count;
        let has_count = seg.has_count;
        let is_gap = seg.is_gap;

        // Carry the previous active region across interior lines up to `line`.
        if let Some((prev_line, prev_count)) = active
            && line > prev_line
        {
            // Any segment starting at column 1 begins on `line` itself, so the
            // previous active region ended on `line - 1`; only segments past
            // column 1 leave the prefix of `line` covered by `prev_count`.
            let end_line = if col <= 1 { line - 1 } else { line };
            if end_line > prev_line {
                let span = (end_line - prev_line) as usize;
                *total_expanded = total_expanded.saturating_add(span);
                if *total_expanded > MAX_TOTAL_LINES {
                    return Err(ParseError::LlvmCov(format!(
                        "Export expands to more than {MAX_TOTAL_LINES} covered lines"
                    )));
                }
                for ln in (prev_line + 1)..=end_line {
                    let entry = line_counts.entry(ln).or_insert(0);
                    *entry = (*entry).max(prev_count);
                }
            }
        }

        if has_count && !is_gap {
            if !line_counts.contains_key(&line) {
                *total_expanded = total_expanded.saturating_add(1);
                if *total_expanded > MAX_TOTAL_LINES {
                    return Err(ParseError::LlvmCov(format!(
                        "Export expands to more than {MAX_TOTAL_LINES} covered lines"
                    )));
                }
            }
            let entry = line_counts.entry(line).or_insert(0);
            *entry = (*entry).max(count);
            active = Some((line, count));
        } else {
            active = None;
        }
    }

    Ok(line_counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_LLVM_COV: &str = r#"{
        "type": "llvm.coverage.json.export",
        "version": "2.0.1",
        "data": [
            {
                "files": [
                    {
                        "filename": "src/main.rs",
                        "segments": [
                            [1, 1, 5, true, true],
                            [2, 1, 0, false, false],
                            [3, 1, 0, true, true],
                            [4, 1, 0, false, false],
                            [5, 1, 3, true, true],
                            [6, 1, 0, false, false]
                        ],
                        "summary": {
                            "lines": { "count": 3, "covered": 2, "percent": 66.67 },
                            "branches": { "count": 2, "covered": 1, "percent": 50.0 }
                        }
                    },
                    {
                        "filename": "src/lib.rs",
                        "segments": [
                            [1, 1, 10, true, true],
                            [2, 1, 10, true, true],
                            [3, 1, 0, false, false]
                        ],
                        "summary": {
                            "lines": { "count": 2, "covered": 2, "percent": 100.0 },
                            "branches": { "count": 0, "covered": 0, "percent": 0.0 }
                        }
                    }
                ],
                "totals": {
                    "lines": { "count": 5, "covered": 4, "percent": 80.0 },
                    "branches": { "count": 2, "covered": 1, "percent": 50.0 }
                }
            }
        ]
    }"#;

    #[test]
    fn parse_llvm_cov_basic() {
        let meta = LlvmCovMeta {
            project_id: Some("rust-app".into()),
            project_name: Some("Rust App".into()),
            commit_sha: Some("def456".into()),
            branch: Some("main".into()),
            target: None,
        };
        let (report, snapshot) = parse(SAMPLE_LLVM_COV, &meta).unwrap();

        assert_eq!(report.format, "llvm-cov");
        assert_eq!(report.project.id, "rust-app");
        assert_eq!(report.files.len(), 2);

        let main_rs = report
            .files
            .iter()
            .find(|f| f.path == "src/main.rs")
            .unwrap();
        assert_eq!(main_rs.lines.len(), 3);

        // Totals from export
        assert_eq!(snapshot.lines_covered, 4);
        assert_eq!(snapshot.lines_total, 5);
        assert_eq!(snapshot.branches_covered, 1);
        assert_eq!(snapshot.branches_total, 2);
        assert_eq!(snapshot.file_count, 2);
    }

    #[test]
    fn expands_multiline_region_between_segments() {
        // Function starts on line 10 with count 4 and ends at line 14 col 2.
        // Interior lines 11, 12, 13, 14 must inherit count 4.
        let json = r#"{
            "data": [{
                "files": [{
                    "filename": "src/fn.rs",
                    "segments": [
                        [10, 1, 4, true, true, false],
                        [14, 2, 0, false, false, false]
                    ]
                }]
            }]
        }"#;
        let (report, snapshot) = parse(json, &LlvmCovMeta::default()).unwrap();
        let line_nums: Vec<(i32, i64)> = report.files[0]
            .lines
            .iter()
            .map(|l| (l.line_number, l.hit_count))
            .collect();
        assert_eq!(line_nums, vec![(10, 4), (11, 4), (12, 4), (13, 4), (14, 4)]);
        assert_eq!(snapshot.lines_covered, 5);
        assert_eq!(snapshot.lines_total, 5);
    }

    #[test]
    fn merges_multiple_data_entries_and_honors_custom_target() {
        let json = r#"{
            "data": [
                { "files": [{ "filename": "src/a.rs", "segments": [[1,1,0,true,true],[2,1,0,false,false]] }] },
                { "files": [{ "filename": "src/a.rs", "segments": [[1,1,3,true,true],[2,1,0,false,false]] }] }
            ]
        }"#;
        let meta = LlvmCovMeta {
            target: Some("integration".into()),
            ..Default::default()
        };
        let (report, snapshot) = parse(json, &meta).unwrap();
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].lines[0].hit_count, 3);
        assert_eq!(snapshot.target, "integration");
    }

    #[test]
    fn parse_llvm_cov_empty_data_fails() {
        let json = r#"{"type":"llvm.coverage.json.export","version":"2.0.1","data":[]}"#;
        let meta = LlvmCovMeta::default();
        assert!(parse(json, &meta).is_err());
    }

    #[test]
    fn parse_llvm_cov_defaults_project_info() {
        let json = r#"{
            "data": [{
                "files": [{
                    "filename": "main.go",
                    "segments": [[1,1,1,true,true],[2,1,0,false,false]]
                }]
            }]
        }"#;
        let meta = LlvmCovMeta::default();
        let (report, _) = parse(json, &meta).unwrap();
        assert_eq!(report.project.id, "llvm-cov-project");
        assert_eq!(report.project.name, "llvm-cov import");
    }
}
