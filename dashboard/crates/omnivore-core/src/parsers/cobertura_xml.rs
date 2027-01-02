//! Cobertura XML coverage parser.
//!
//! Supported by pytest-cov (`--cov-report=xml`), Jest/Istanbul (`cobertura`),
//! Coverlet (.NET), `cargo-tarpaulin --out Xml`, `gocover-cobertura`, Ruby
//! SimpleCov, and PHPUnit.
//!
//! ## Merging semantics
//!
//! Cobertura organizes lines under `<class filename="...">`, and a single
//! source file frequently contains multiple classes (e.g. inner classes in
//! Java/C# or multiple classes in a Python module). We merge all `<class>`
//! entries that share the same normalized `filename` by taking the maximum hit
//! count per line and merging per-line branch condition counts so no file or
//! line is double-counted.
//!
//! ## Security
//!
//! `quick-xml` never resolves external DTDs or entities, and we strip the XML
//! declaration and DOCTYPE prolog before deserializing.

use crate::model::coverage::{
    CoverageSnapshot, CoverageSummary, FileCoverage, LineCoverage, MAX_LINE_NUMBER, OmnivoreReport,
    ProjectInfo, source, target,
};
use crate::parsers::{
    IngestMeta, MAX_TOTAL_LINES, ParseError, normalize_report_path, safe_ratio, strip_xml_prolog,
};
use serde::Deserialize;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Deserialize)]
struct Coverage {
    #[serde(rename = "@branches-covered", default)]
    branches_covered: Option<i64>,
    #[serde(rename = "@branches-valid", default)]
    branches_valid: Option<i64>,
    #[serde(rename = "packages", default)]
    packages_blocks: Vec<Packages>,
}

#[derive(Debug, Deserialize)]
struct Packages {
    #[serde(rename = "package", default)]
    packages: Vec<Package>,
}

#[derive(Debug, Deserialize)]
struct Package {
    #[serde(rename = "classes", default)]
    classes_blocks: Vec<Classes>,
}

#[derive(Debug, Deserialize)]
struct Classes {
    #[serde(rename = "class", default)]
    classes: Vec<Class>,
}

#[derive(Debug, Deserialize)]
struct Class {
    #[serde(rename = "@filename", default)]
    filename: String,
    #[serde(rename = "lines", default)]
    lines_blocks: Vec<Lines>,
}

#[derive(Debug, Deserialize)]
struct Lines {
    #[serde(rename = "line", default)]
    lines: Vec<Line>,
}

#[derive(Debug, Deserialize)]
struct Line {
    #[serde(rename = "@number")]
    number: i32,
    #[serde(rename = "@hits", default)]
    hits: i64,
    #[serde(rename = "@branch", default)]
    branch: Option<String>,
    #[serde(rename = "@condition-coverage", default)]
    condition_coverage: Option<String>,
}

struct FileAccum {
    lines: BTreeMap<i32, i64>,
    /// Per-line `(covered, total)` branches keyed by line number so duplicate
    /// `<class>` entries for the same file don't double-count branches on the same line.
    branches: HashMap<i32, (i64, i64)>,
}

/// Parse a Cobertura XML coverage report into `(OmnivoreReport, CoverageSnapshot)`.
pub fn parse(
    xml: &str,
    meta: &IngestMeta,
) -> Result<(OmnivoreReport, CoverageSnapshot), ParseError> {
    let document = strip_xml_prolog(xml);
    let cov: Coverage = quick_xml::de::from_str(document)
        .map_err(|e| ParseError::Cobertura(format!("Malformed XML: {e}")))?;

    let mut by_file: BTreeMap<String, FileAccum> = BTreeMap::new();
    let mut total_line_records: usize = 0;

    for pkgs in &cov.packages_blocks {
        for pkg in &pkgs.packages {
            for classes in &pkg.classes_blocks {
                for class in &classes.classes {
                    let filename = normalize_report_path(&class.filename);
                    if filename.is_empty() {
                        continue;
                    }
                    let accum = by_file.entry(filename).or_insert_with(|| FileAccum {
                        lines: BTreeMap::new(),
                        branches: HashMap::new(),
                    });

                    for lines_block in &class.lines_blocks {
                        for line in &lines_block.lines {
                            if !(1..=MAX_LINE_NUMBER).contains(&line.number) {
                                continue;
                            }
                            let hits = line.hits.max(0);
                            match accum.lines.entry(line.number) {
                                Entry::Vacant(v) => {
                                    total_line_records += 1;
                                    if total_line_records > MAX_TOTAL_LINES {
                                        return Err(ParseError::Cobertura(format!(
                                            "Report exceeds maximum of {MAX_TOTAL_LINES} covered lines"
                                        )));
                                    }
                                    v.insert(hits);
                                }
                                Entry::Occupied(mut o) => {
                                    if hits > *o.get() {
                                        *o.get_mut() = hits;
                                    }
                                }
                            }

                            let is_branch = line
                                .branch
                                .as_deref()
                                .is_some_and(|b| b.eq_ignore_ascii_case("true"));
                            if is_branch
                                && let Some((covered, total)) = line
                                    .condition_coverage
                                    .as_deref()
                                    .and_then(parse_condition_coverage)
                            {
                                let b_entry = accum.branches.entry(line.number).or_insert((0, 0));
                                b_entry.0 = b_entry.0.max(covered);
                                b_entry.1 = b_entry.1.max(total);
                                if b_entry.0 > b_entry.1 {
                                    b_entry.1 = b_entry.0;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut files: Vec<FileCoverage> = Vec::with_capacity(by_file.len());
    let mut total_lines: i64 = 0;
    let mut total_lines_covered: i64 = 0;
    let mut total_branches: i64 = 0;
    let mut total_branches_covered: i64 = 0;

    for (path, accum) in by_file {
        if accum.lines.is_empty() {
            continue;
        }
        let lines: Vec<LineCoverage> = accum
            .lines
            .into_iter()
            .map(|(line_number, hit_count)| LineCoverage {
                line_number,
                hit_count,
            })
            .collect();

        let file_lines_total = lines.len() as i64;
        let file_lines_covered = lines.iter().filter(|l| l.hit_count > 0).count() as i64;
        let file_branches_covered: i64 = accum
            .branches
            .values()
            .map(|(c, _)| *c)
            .fold(0i64, i64::saturating_add);
        let file_branches_total: i64 = accum
            .branches
            .values()
            .map(|(_, t)| *t)
            .fold(0i64, i64::saturating_add);

        total_lines = total_lines.saturating_add(file_lines_total);
        total_lines_covered = total_lines_covered.saturating_add(file_lines_covered);
        total_branches_covered = total_branches_covered.saturating_add(file_branches_covered);
        total_branches = total_branches.saturating_add(file_branches_total);

        files.push(FileCoverage {
            path,
            line_rate: safe_ratio(file_lines_covered, file_lines_total),
            branch_rate: safe_ratio(file_branches_covered, file_branches_total),
            lines,
            branches_covered: file_branches_covered,
            branches_total: file_branches_total,
            source_content: None,
        });
    }

    if files.is_empty() {
        return Err(ParseError::Cobertura(
            "No file coverage records found in Cobertura XML".into(),
        ));
    }

    // Fall back to top-level Cobertura branch attributes if per-line
    // condition-coverage attributes were omitted by the producer.
    if total_branches == 0
        && let (Some(bc), Some(bv)) = (cov.branches_covered, cov.branches_valid)
        && bv > 0
    {
        total_branches_covered = bc.clamp(0, bv);
        total_branches = bv;
    }

    let project_id = meta
        .project_id
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    let project_name = meta
        .project_name
        .clone()
        .unwrap_or_else(|| project_id.clone());
    let report_target = meta
        .target
        .clone()
        .unwrap_or_else(|| target::COBERTURA.to_string());

    let mut report = OmnivoreReport {
        version: "0.1.0".to_string(),
        format: "cobertura".to_string(),
        project: ProjectInfo {
            id: project_id,
            name: project_name,
            commit_sha: meta.commit_sha.clone(),
            branch: meta.branch.clone(),
            target: report_target,
            source: Some(source::COBERTURA.to_string()),
        },
        coverage: CoverageSummary {
            line_rate: safe_ratio(total_lines_covered, total_lines),
            branch_rate: safe_ratio(total_branches_covered, total_branches),
            lines_covered: total_lines_covered,
            lines_total: total_lines,
            branches_covered: total_branches_covered,
            branches_total: total_branches,
        },
        files,
    };

    let snapshot = CoverageSnapshot::from_report(&mut report, Some(source::COBERTURA));
    Ok((report, snapshot))
}

/// Parse Cobertura's `condition-coverage` attribute, e.g. `"50% (1/2)"` -> `Some((1, 2))`.
fn parse_condition_coverage(raw: &str) -> Option<(i64, i64)> {
    let start = raw.find('(')?;
    let end = raw[start + 1..].find(')')?;
    let fraction = &raw[start + 1..start + 1 + end];
    let (cov_str, tot_str) = fraction.split_once('/')?;
    let covered = cov_str.trim().parse::<i64>().ok()?;
    let total = tot_str.trim().parse::<i64>().ok()?;
    if covered >= 0 && total > 0 && covered <= total {
        Some((covered, total))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_COBERTURA: &str = r#"<?xml version="1.0" ?>
<!DOCTYPE coverage SYSTEM "http://cobertura.sourceforge.net/xml/coverage-04.dtd">
<coverage line-rate="0.75" branch-rate="0.5" lines-covered="3" lines-valid="4" branches-covered="1" branches-valid="2" version="7.6.0">
  <packages>
    <package name="app" line-rate="0.75" branch-rate="0.5">
      <classes>
        <class name="calc.py" filename="src/calc.py" line-rate="0.75" branch-rate="0.5">
          <lines>
            <line number="1" hits="3"/>
            <line number="2" hits="2" branch="true" condition-coverage="50% (1/2)"/>
            <line number="3" hits="1"/>
            <line number="4" hits="0"/>
          </lines>
        </class>
      </classes>
    </package>
  </packages>
</coverage>"#;

    #[test]
    fn parse_cobertura_basic() {
        let meta = IngestMeta {
            project_id: Some("py-svc".into()),
            project_name: Some("Python Service".into()),
            commit_sha: Some("abc1234".into()),
            branch: Some("main".into()),
            target: None,
        };
        let (report, snap) = parse(SAMPLE_COBERTURA, &meta).unwrap();
        assert_eq!(report.project.id, "py-svc");
        assert_eq!(snap.target, target::COBERTURA);
        assert_eq!(snap.source, source::COBERTURA);
        assert_eq!(snap.lines_covered, 3);
        assert_eq!(snap.lines_total, 4);
        assert!((snap.line_rate - 0.75).abs() < 1e-6);
        assert_eq!(snap.branches_covered, 1);
        assert_eq!(snap.branches_total, 2);
        assert!((snap.branch_rate - 0.5).abs() < 1e-6);
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].path, "src/calc.py");
    }

    #[test]
    fn merges_multiple_classes_in_same_file_and_honors_custom_target() {
        let xml = r#"
<coverage>
  <packages>
    <package name="pkg">
      <classes>
        <class name="Outer" filename="src\User.cs">
          <lines>
            <line number="10" hits="1"/>
            <line number="11" hits="0"/>
          </lines>
        </class>
        <class name="Outer.Inner" filename="src\User.cs">
          <lines>
            <line number="11" hits="4"/>
            <line number="20" hits="0"/>
          </lines>
        </class>
      </classes>
    </package>
  </packages>
</coverage>"#;
        let meta = IngestMeta {
            project_id: Some("dotnet-app".into()),
            target: Some("unit".into()),
            ..Default::default()
        };
        let (report, snap) = parse(xml, &meta).unwrap();
        assert_eq!(snap.target, "unit");
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].path, "src/User.cs");
        assert_eq!(snap.lines_total, 3);
        assert_eq!(snap.lines_covered, 2);
        let l11 = report.files[0]
            .lines
            .iter()
            .find(|l| l.line_number == 11)
            .unwrap();
        assert_eq!(l11.hit_count, 4);
    }

    #[test]
    fn empty_cobertura_fails() {
        let xml = r#"<coverage><packages></packages></coverage>"#;
        let err = parse(xml, &IngestMeta::default()).unwrap_err();
        assert!(matches!(err, ParseError::Cobertura(_)));
    }

    #[test]
    fn parses_condition_coverage_strings() {
        assert_eq!(parse_condition_coverage("50% (1/2)"), Some((1, 2)));
        assert_eq!(parse_condition_coverage("100% (4/4)"), Some((4, 4)));
        assert_eq!(parse_condition_coverage("0% (0/2)"), Some((0, 2)));
        assert_eq!(parse_condition_coverage("invalid"), None);
    }
}
