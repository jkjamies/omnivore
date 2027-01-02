use crate::model::coverage::{
    CoverageSnapshot, CoverageSummary, FileCoverage, LineCoverage, MAX_LINE_NUMBER, OmnivoreReport,
    ProjectInfo, source,
};
use crate::parsers::{IngestMeta, ParseError};

/// Ceiling on the total number of covered lines one profile may expand to.
///
/// Bounds the aggregate the way `MAX_LINE_NUMBER` bounds a single block: many
/// individually plausible blocks still add up. Comfortably above any real Go
/// codebase — the Go standard library is well under a million lines.
const MAX_TOTAL_LINES: usize = 2_000_000;

/// Metadata not present in Go coverprofile — must be supplied externally.
pub type GoCoverprofileMeta = IngestMeta;

/// Parse a Go coverprofile into an Omnivore report.
///
/// Go coverprofile format:
/// ```text
/// mode: count
/// github.com/foo/bar/pkg/file.go:10.2,15.3 2 5
/// ```
/// Each line after the mode header is: `file:startLine.startCol,endLine.endCol numStatements count`
///
/// We expand each block into per-line DA-style records, taking the max count when
/// blocks overlap on the same line.
pub fn parse(
    input: &str,
    meta: &GoCoverprofileMeta,
) -> Result<(OmnivoreReport, CoverageSnapshot), ParseError> {
    // Map: filename -> (line_number -> max_count)
    let mut files: std::collections::BTreeMap<String, std::collections::HashMap<i32, i64>> =
        std::collections::BTreeMap::new();

    let mut has_mode_line = false;
    let mut total_expanded: usize = 0;

    for raw_line in input.lines() {
        let line = raw_line.trim_start_matches('\u{feff}').trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("mode:") {
            has_mode_line = true;
            continue;
        }

        // Parse: file:startLine.startCol,endLine.endCol numStatements count
        let Some(colon_idx) = line.rfind(':') else {
            continue;
        };
        let raw_file_name = &line[..colon_idx];
        if raw_file_name.is_empty() {
            continue;
        }
        let file_name_cow: std::borrow::Cow<'_, str> = if raw_file_name.contains('\\') {
            std::borrow::Cow::Owned(raw_file_name.replace('\\', "/"))
        } else {
            std::borrow::Cow::Borrowed(raw_file_name)
        };
        let file_name = file_name_cow.as_ref();
        let rest = &line[colon_idx + 1..];

        let mut parts = rest.split_whitespace();
        let Some(range_part) = parts.next() else {
            continue;
        };
        let Some(last_part) = parts.last() else {
            continue;
        };

        let count: i64 = match last_part.parse::<i64>() {
            Ok(c) => c.max(0),
            Err(_) => continue,
        };

        // Parse "startLine.startCol,endLine.endCol"
        let Some((start_str, end_str)) = range_part.split_once(',') else {
            continue;
        };
        if end_str.contains(',') {
            continue;
        }
        let start_line = parse_line_num(start_str);
        let end_line = parse_line_num(end_str);

        // Go is the one format where a record *expands*: a block is a line
        // range, and every line in it becomes a coverage record. That makes the
        // output size unbounded in the input value rather than the input size —
        // `a.go:1.0,2000000000.0 1 1` is 33 bytes and asks for two billion
        // entries. Ingest is unauthenticated by default, so a request that fits
        // in a tweet could exhaust the server's memory; measured before this
        // bound, an end line of 5,000,000 already cost 18 seconds and hundreds
        // of megabytes.
        //
        // Reject rather than clamp. A block claiming to span more lines than any
        // real file has is not a report we can salvage, and silently truncating
        // it would report coverage the profile never described.
        if start_line < 1 || end_line < start_line || end_line > MAX_LINE_NUMBER {
            return Err(ParseError::GoCoverprofile(format!(
                "Block range {start_line}..{end_line} is not a plausible source line range \
                 (line numbers must be 1..={MAX_LINE_NUMBER})"
            )));
        }

        total_expanded = total_expanded.saturating_add((end_line - start_line + 1) as usize);
        if total_expanded > MAX_TOTAL_LINES {
            return Err(ParseError::GoCoverprofile(format!(
                "Profile expands to more than {MAX_TOTAL_LINES} covered lines"
            )));
        }

        let file_lines = match files.get_mut(file_name) {
            Some(m) => m,
            None => files.entry(file_name.to_string()).or_default(),
        };
        for ln in start_line..=end_line {
            let existing = file_lines.entry(ln).or_insert(0);
            if count > *existing {
                *existing = count;
            }
        }
    }

    if !has_mode_line {
        return Err(ParseError::GoCoverprofile("Missing mode: header".into()));
    }
    if files.is_empty() {
        return Err(ParseError::GoCoverprofile("No coverage data found".into()));
    }

    // Strip common module prefix to get relative paths
    let prefix = find_common_prefix(&files);

    // Build FileCoverage entries (BTreeMap keys are already sorted)
    let mut file_coverages: Vec<FileCoverage> = Vec::with_capacity(files.len());
    let mut total_lines: i64 = 0;
    let mut total_hit: i64 = 0;

    for (file_name, line_map) in files {
        let rel_path = file_name.strip_prefix(&prefix).unwrap_or(&file_name);

        let mut lines: Vec<LineCoverage> = Vec::with_capacity(line_map.len());
        let mut file_hit = 0i64;
        for (ln, count) in line_map {
            lines.push(LineCoverage {
                line_number: ln,
                hit_count: count,
            });
            if count > 0 {
                file_hit += 1;
            }
        }
        lines.sort_unstable_by_key(|l| l.line_number);

        let file_total = lines.len() as i64;
        let line_rate = crate::parsers::safe_ratio(file_hit, file_total);

        total_lines += file_total;
        total_hit += file_hit;

        file_coverages.push(FileCoverage {
            path: rel_path.to_string(),
            line_rate,
            branch_rate: 0.0, // Go coverprofile doesn't have branch data
            lines,
            // Zero totals mark "this format carries no branch data", which
            // keeps these files out of weighted branch rollups entirely rather
            // than dragging them toward 0%.
            branches_covered: 0,
            branches_total: 0,
            source_content: None,
        });
    }

    let line_rate = crate::parsers::safe_ratio(total_hit, total_lines);

    let project_id = meta
        .project_id
        .clone()
        .unwrap_or_else(|| "go-project".into());
    let project_name = meta
        .project_name
        .clone()
        .unwrap_or_else(|| "go import".into());
    let target_name = meta
        .target
        .clone()
        .unwrap_or_else(|| crate::model::coverage::target::GO_COVER.into());

    let mut report = OmnivoreReport {
        version: "0.1.0".into(),
        format: "go-coverprofile".into(),
        project: ProjectInfo {
            id: project_id,
            name: project_name,
            commit_sha: meta.commit_sha.clone(),
            branch: meta.branch.clone(),
            target: target_name,
            source: Some(source::GO.into()),
        },
        coverage: CoverageSummary {
            line_rate,
            branch_rate: 0.0,
            lines_covered: total_hit,
            lines_total: total_lines,
            branches_covered: 0,
            branches_total: 0,
        },
        files: file_coverages,
    };

    let snapshot = CoverageSnapshot::from_report(&mut report, Some(source::GO));
    Ok((report, snapshot))
}

fn parse_line_num(s: &str) -> i32 {
    let dot_idx = s.find('.');
    let num_part = match dot_idx {
        Some(i) => &s[..i],
        None => s,
    };
    num_part.parse().unwrap_or(0)
}

/// Strip the Go module prefix (e.g. `github.com/owner/repo/`) without stripping
/// the entire directory path on single-file or single-package profiles.
fn find_common_prefix(
    files: &std::collections::BTreeMap<String, std::collections::HashMap<i32, i64>>,
) -> String {
    let Some(first) = files.keys().next().map(String::as_str) else {
        return String::new();
    };
    let Some(last) = files.keys().next_back().map(String::as_str) else {
        return String::new();
    };

    // If only a single file is present, never strip its local package path —
    // only strip a standard `host.tld/owner/repo/` Go module prefix if present.
    if files.len() == 1 {
        let parts: Vec<&str> = first.split('/').collect();
        if parts.len() > 3 && parts[0].contains('.') {
            return format!("{}/{}/{}/", parts[0], parts[1], parts[2]);
        }
        return String::new();
    }

    // Because `BTreeMap` keys are sorted lexicographically, the longest common
    // directory prefix across all keys equals the common directory prefix of
    // just the first and last keys (O(depth) instead of O(N * depth)).
    let mut last_valid = 0;
    for (i, ch) in first.char_indices() {
        if ch != '/' {
            continue;
        }
        let prefix = &first[..=i];
        if last.starts_with(prefix) {
            last_valid = i + 1;
        } else {
            break;
        }
    }

    if last_valid == 0 {
        return String::new();
    }

    let prefix = &first[..last_valid];
    let all_bare = files.keys().all(|n| !n[last_valid..].contains('/'));
    if all_bare {
        let segs: Vec<&str> = prefix.trim_end_matches('/').split('/').collect();
        if segs.len() > 3 && segs[0].contains('.') {
            // Standard `host.tld/owner/repo/pkg/{a,b}.go`: cap at `host.tld/owner/repo/`.
            return format!("{}/{}/{}/", segs[0], segs[1], segs[2]);
        }
        if !(segs.len() == 3 && segs[0].contains('.')) {
            // For non-domain modules (`myapp/pkg/{a,b}.go`), 2-segment domain
            // prefixes (`example.com/pkg/{a,b}.go`), or single-dir layouts
            // (`pkg/{a,b}.go`), back up one segment so files keep their package
            // directory instead of collapsing to bare filenames.
            if segs.len() <= 1 {
                return String::new();
            }
            return format!("{}/", segs[..segs.len() - 1].join("/"));
        }
    }

    prefix.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Go block is a line *range*, so output size scales with the numbers in
    /// the input rather than its length. Without a bound, 33 bytes asks for two
    /// billion entries — on an endpoint that is unauthenticated by default.
    #[test]
    fn rejects_a_block_range_no_real_file_could_have() {
        let meta = IngestMeta::default();
        let input = "mode: set\na.go:1.0,2000000000.0 1 1\n";
        let err = parse(input, &meta).unwrap_err();
        assert!(
            err.to_string().contains("plausible source line range"),
            "expected a range rejection, got: {err}"
        );
    }

    #[test]
    fn rejects_inverted_and_zero_ranges() {
        let meta = IngestMeta::default();
        for bad in ["a.go:9.0,2.0 1 1", "a.go:0.0,5.0 1 1", "a.go:-3.0,5.0 1 1"] {
            let input = format!("mode: set\n{bad}\n");
            assert!(parse(&input, &meta).is_err(), "should reject: {bad}");
        }
    }

    /// Individually plausible blocks still add up, so the aggregate is bounded
    /// too.
    #[test]
    fn rejects_a_profile_that_expands_past_the_total_ceiling() {
        let meta = IngestMeta::default();
        let mut input = String::from("mode: set\n");
        for i in 0..3 {
            input.push_str(&format!("f{i}.go:1.0,{MAX_LINE_NUMBER}.0 1 1\n"));
        }
        let err = parse(&input, &meta).unwrap_err();
        assert!(
            err.to_string().contains("expands to more than"),
            "expected a total-size rejection, got: {err}"
        );
    }

    #[test]
    fn still_accepts_an_ordinary_profile() {
        let meta = IngestMeta::default();
        let (report, _) = parse("mode: set\na.go:10.2,14.3 2 5\n", &meta).unwrap();
        assert_eq!(report.files[0].lines.len(), 5);
    }

    const SAMPLE_COVERPROFILE: &str = "\
mode: count
github.com/jkjamies/omnivore/go-test-rig/model/task.go:10.2,15.3 2 5
github.com/jkjamies/omnivore/go-test-rig/model/task.go:17.1,20.2 1 0
github.com/jkjamies/omnivore/go-test-rig/usecase/usecase.go:5.2,8.3 1 3
";

    #[test]
    fn parse_basic() {
        let meta = GoCoverprofileMeta {
            project_id: Some("my-go-project".into()),
            project_name: Some("My Go Project".into()),
            commit_sha: Some("def456".into()),
            branch: Some("main".into()),
            target: None,
        };
        let (report, snapshot) = parse(SAMPLE_COVERPROFILE, &meta).unwrap();

        assert_eq!(report.format, "go-coverprofile");
        assert_eq!(report.project.id, "my-go-project");
        assert_eq!(report.files.len(), 2);

        // model/task.go: lines 10-15 hit (count=5), lines 17-20 not hit (count=0)
        assert_eq!(report.files[0].path, "model/task.go");
        let task_lines = &report.files[0].lines;
        assert!(
            task_lines
                .iter()
                .any(|l| l.line_number == 10 && l.hit_count == 5)
        );
        assert!(
            task_lines
                .iter()
                .any(|l| l.line_number == 17 && l.hit_count == 0)
        );

        // usecase/usecase.go: lines 5-8 hit (count=3)
        assert_eq!(report.files[1].path, "usecase/usecase.go");

        // Snapshot aggregates
        assert_eq!(snapshot.project_id, "my-go-project");
        assert!(snapshot.lines_covered > 0);
        assert!(snapshot.lines_total > 0);
        assert_eq!(snapshot.branches_total, 0); // Go has no branch data
    }

    #[test]
    fn single_file_preserves_package_directory() {
        let input = "mode: count\ngithub.com/acme/svc/internal/auth/login.go:10.1,12.1 1 1\n";
        let (report, _) = parse(input, &GoCoverprofileMeta::default()).unwrap();
        assert_eq!(report.files[0].path, "internal/auth/login.go");
    }

    #[test]
    fn parse_missing_mode_fails() {
        let meta = GoCoverprofileMeta::default();
        let result = parse("some/file.go:1.1,2.1 1 1", &meta);
        assert!(result.is_err());
    }

    #[test]
    fn parse_empty_data_fails() {
        let meta = GoCoverprofileMeta::default();
        let result = parse("mode: count\n", &meta);
        assert!(result.is_err());
    }

    #[test]
    fn parse_defaults_project_info() {
        let input = "mode: count\nfoo.go:1.1,2.1 1 1\n";
        let meta = GoCoverprofileMeta::default();
        let (report, _) = parse(input, &meta).unwrap();
        assert_eq!(report.project.id, "go-project");
        assert_eq!(report.project.name, "go import");
    }

    #[test]
    fn parse_overlapping_blocks_takes_max() {
        let input = "\
mode: count
foo.go:1.1,5.1 2 3
foo.go:3.1,7.1 2 10
";
        let meta = GoCoverprofileMeta::default();
        let (report, _) = parse(input, &meta).unwrap();
        let lines = &report.files[0].lines;
        // Line 3 should have max(3, 10) = 10
        let line3 = lines.iter().find(|l| l.line_number == 3).unwrap();
        assert_eq!(line3.hit_count, 10);
        // Line 1 should have 3 (only from first block)
        let line1 = lines.iter().find(|l| l.line_number == 1).unwrap();
        assert_eq!(line1.hit_count, 3);
    }
}
