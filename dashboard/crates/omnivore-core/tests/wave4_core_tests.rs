use omnivore_core::model::coverage::MAX_LINE_NUMBER;
use omnivore_core::parsers::{
    IngestMeta, cobertura_xml, jacoco_xml, lcov, omnivore_json, python_coverage,
};
use omnivore_core::validation::{
    has_url_dot_segments, is_safe_repo_path, percent_encode_path_segment, validate_project_id,
};

#[test]
fn validation_blocks_whitespace_dot_traversal_and_whatwg_dot_segments() {
    // Trailing/leading spaces around dot segments must never pass is_safe_repo_path
    // (WHATWG URL parsing strips trailing spaces before dot-segment resolution).
    for bad in [
        ".. ",
        ". ",
        " ..",
        " .",
        "a/.. ",
        "a/ .. /b",
        "a/   /b",
        " src/main.rs",
        "src/main.rs ",
        "a/\t/b",
    ] {
        assert!(
            !is_safe_repo_path(bad),
            "expected is_safe_repo_path to reject {bad:?}"
        );
    }
    assert!(is_safe_repo_path("src/My File.kt"));
    assert!(is_safe_repo_path(".github/workflows/ci.yml"));

    // Project IDs must reject leading/trailing whitespace (including ".. ").
    for bad_id in [".. ", " ..", " my-proj", "my-proj ", "  "] {
        assert!(
            validate_project_id(bad_id).is_err(),
            "expected validate_project_id to reject {bad_id:?}"
        );
    }
    assert!(validate_project_id("my-proj_1").is_ok());

    // Exact dot segments are percent-encoded for RFC 3986 callers.
    assert_eq!(percent_encode_path_segment("."), "%2E");
    assert_eq!(percent_encode_path_segment(".."), "%2E%2E");
    assert_eq!(percent_encode_path_segment("a.b"), "a.b");

    // WHATWG dot-segment detector blocks browser URL pivots.
    for bad_url_path in [
        "../../../../settings",
        "%2E%2E/settings",
        "a/.%2e/b",
        "a/%2e./b",
        "a/%2E/b",
        "/etc/passwd",
        "\\etc\\passwd",
        "a\\..\\b",
    ] {
        assert!(
            has_url_dot_segments(bad_url_path),
            "expected has_url_dot_segments to flag {bad_url_path:?}"
        );
    }
    for ok_url_path in [
        "src/main.rs",
        ".github/workflows/ci.yml",
        "src/foo..bar.rs",
        "app/src/v1.2/File.kt",
    ] {
        assert!(
            !has_url_dot_segments(ok_url_path),
            "expected has_url_dot_segments to allow {ok_url_path:?}"
        );
    }
}

#[test]
fn python_coverage_aggregates_from_files_normalizes_paths_and_ignores_forged_totals() {
    // Attacker sets totals to 100/100 (100%) while actual parsed files are 1/4 (25%),
    // duplicates paths with Windows backslashes and `./`, includes a dotfile `.github/ci.py`,
    // and injects implausible line numbers.
    let json = format!(
        r#"{{
            "meta": {{ "format": 3, "version": "7.6.0", "branch_coverage": true }},
            "files": {{
                "./pkg\\app.py": {{
                    "executed_lines": [1, 0, -5, {}],
                    "missing_lines": [2, 3],
                    "summary": {{ "num_branches": 4, "covered_branches": 1 }}
                }},
                "pkg/app.py": {{
                    "executed_lines": [2],
                    "missing_lines": [3, 4],
                    "summary": {{ "num_branches": 4, "covered_branches": 2 }}
                }},
                ".github/check.py": {{
                    "executed_lines": [],
                    "missing_lines": [10],
                    "summary": {{ "num_branches": 0, "covered_branches": 0 }}
                }}
            }},
            "totals": {{
                "covered_lines": 100,
                "num_statements": 100,
                "num_branches": 99,
                "covered_branches": 99
            }}
        }}"#,
        MAX_LINE_NUMBER + 1
    );

    let (report, snap) = python_coverage::parse(&json, &IngestMeta::default()).unwrap();
    // 2 merged files: `.github/check.py` (0/1) and `pkg/app.py` (lines 1,2 covered; 3,4 missed -> 2/4)
    assert_eq!(report.files.len(), 2);
    assert!(report.files.iter().any(|f| f.path == ".github/check.py"));
    assert!(report.files.iter().any(|f| f.path == "pkg/app.py"));
    assert_eq!(snap.lines_total, 5);
    assert_eq!(snap.lines_covered, 2);
    assert!((snap.line_rate - 0.4).abs() < 1e-6);
    assert_eq!(snap.branches_total, 4);
    assert_eq!(snap.branches_covered, 2);
}

#[test]
fn lcov_resets_stray_branch_state_clamps_brh_normalizes_paths_and_filters_implausible_lines() {
    let input = format!(
        "\
BRF:99
BRH:99
BRDA:1,0,0,1
SF:.\\src\\app.ts
DA:1,1
DA:0,1
DA:{},1
BRF:10
BRH:2
end_of_record
BRF:50
BRH:50
SF:./src/app.ts
DA:1,2
DA:2,0
BRF:2
BRH:5
end_of_record
SF:.github/helper.ts
DA:1,1
BRDA:{},0,0,1
end_of_record
",
        MAX_LINE_NUMBER + 10,
        MAX_LINE_NUMBER + 10
    );

    let (report, snap) = lcov::parse(&input, &IngestMeta::default()).unwrap();
    assert_eq!(report.files.len(), 2);

    let app = report
        .files
        .iter()
        .find(|f| f.path == "src/app.ts")
        .expect("Windows/./ paths should merge to src/app.ts");
    // Only plausible lines 1 and 2 survive.
    assert_eq!(app.lines.len(), 2);
    assert_eq!(app.lines[0].hit_count, 3);
    // Block 1 had BRF:10, BRH:2 -> clamped 2; Block 2 had BRF:2, BRH:5 -> clamped to 2.
    // Merging takes max(10,2)=10 and max(2,2)=2 (never 5/10!).
    assert_eq!(app.branches_total, 10);
    assert_eq!(app.branches_covered, 2);

    let helper = report
        .files
        .iter()
        .find(|f| f.path == ".github/helper.ts")
        .expect("leading dot in .github must be preserved");
    // Stray BRF:50 before SF and implausible BRDA line must both be ignored.
    assert_eq!(helper.branches_total, 0);
    assert_eq!(helper.branches_covered, 0);
    assert_eq!(snap.branches_total, 10);
    assert_eq!(snap.branches_covered, 2);
}

#[test]
fn cobertura_and_jacoco_filter_implausible_lines_and_cap_group_nesting_depth() {
    // Cobertura: implausible line with branch condition-coverage must not contribute branches,
    // and `.github/script.py` must retain its leading dot.
    let cob_xml = format!(
        r#"<coverage>
            <packages><package name="p"><classes>
                <class name="c" filename=".github/script.py">
                    <lines>
                        <line number="1" hits="1"/>
                        <line number="{}" hits="1" branch="true" condition-coverage="100% (4/4)"/>
                    </lines>
                </class>
            </classes></package></packages>
        </coverage>"#,
        MAX_LINE_NUMBER + 1
    );
    let (cob_report, cob_snap) = cobertura_xml::parse(&cob_xml, &IngestMeta::default()).unwrap();
    assert_eq!(cob_report.files[0].path, ".github/script.py");
    assert_eq!(cob_snap.lines_total, 1);
    assert_eq!(cob_snap.branches_total, 0);

    // JaCoCo: implausible line with cb/mb must not contribute branches.
    let jacoco_implausible = format!(
        r#"<report name="r"><package name="com/example">
            <sourcefile name="Foo.kt">
                <line nr="5" mi="0" ci="2" mb="0" cb="0"/>
                <line nr="{}" mi="0" ci="2" mb="2" cb="2"/>
            </sourcefile>
        </package></report>"#,
        MAX_LINE_NUMBER + 5
    );
    let (_, jac_snap) = jacoco_xml::parse(
        &jacoco_implausible,
        &IngestMeta::default(),
        "JVM_UNIT",
        "jacoco",
    )
    .unwrap();
    assert_eq!(jac_snap.lines_total, 1);
    assert_eq!(jac_snap.branches_total, 0);

    // JaCoCo: deeply nested <group> (>64) must return Err instead of stack-overflowing.
    let mut nested = String::from("<report name=\"deep\">");
    for _ in 0..70 {
        nested.push_str("<group>");
    }
    nested.push_str("<package name=\"a\"><sourcefile name=\"A.kt\"><line nr=\"1\" ci=\"1\"/></sourcefile></package>");
    for _ in 0..70 {
        nested.push_str("</group>");
    }
    nested.push_str("</report>");
    let err = jacoco_xml::parse(&nested, &IngestMeta::default(), "JVM_UNIT", "jacoco").unwrap_err();
    assert!(
        err.to_string().contains("maximum depth"),
        "expected depth error, got: {err}"
    );
}

#[test]
fn omnivore_json_deduplicates_sorts_zeros_forged_implausible_and_preserves_summary_only() {
    // 1. Duplicate lines (10x line 1 uncovered; line 2 both 0 and 5; out of order) + duplicate path.
    let dup_json = r#"{
        "version": "0.1.0",
        "format": "omnivore",
        "project": { "id": "dup", "name": "Dup", "target": "JVM_UNIT" },
        "coverage": { "lineRate": 0.9, "branchRate": 0.5, "linesCovered": 99, "linesTotal": 100, "branchesCovered": 1, "branchesTotal": 2 },
        "files": [
            {
                "path": "./src/a.kt",
                "lineRate": 0.5,
                "branchRate": 0.5,
                "branchesCovered": 1,
                "branchesTotal": 4,
                "lines": [
                    { "lineNumber": 2, "hitCount": 0 },
                    { "lineNumber": 1, "hitCount": 0 },
                    { "lineNumber": 1, "hitCount": 0 },
                    { "lineNumber": 2, "hitCount": 5 }
                ]
            },
            {
                "path": "src/a.kt",
                "lineRate": 0.5,
                "branchRate": 0.75,
                "branchesCovered": 3,
                "branchesTotal": 4,
                "lines": [
                    { "lineNumber": 3, "hitCount": 1 }
                ]
            }
        ]
    }"#;
    let (rep, snap) = omnivore_json::parse(dup_json).unwrap();
    assert_eq!(rep.files.len(), 1);
    assert_eq!(rep.files[0].path, "src/a.kt");
    // Sorted unique lines: 1 (0), 2 (5), 3 (1) -> 2/3 covered.
    assert_eq!(
        rep.files[0]
            .lines
            .iter()
            .map(|l| (l.line_number, l.hit_count))
            .collect::<Vec<_>>(),
        vec![(1, 0), (2, 5), (3, 1)]
    );
    assert_eq!(snap.lines_total, 3);
    assert_eq!(snap.lines_covered, 2);
    // Branches merged with max (not double-counted to 8).
    assert_eq!(rep.files[0].branches_total, 4);
    assert_eq!(rep.files[0].branches_covered, 3);
    assert_eq!(snap.branches_total, 4);
    assert_eq!(snap.branches_covered, 3);

    // 2. Forged 500/500 summary with only implausible line numbers across duplicate files must zero out.
    let forged = format!(
        r#"{{
            "version": "0.1.0",
            "format": "omnivore",
            "project": {{ "id": "forged", "name": "Forged", "target": "JVM_UNIT" }},
            "coverage": {{ "lineRate": 1.0, "branchRate": 0.0, "linesCovered": 500, "linesTotal": 500, "branchesCovered": 0, "branchesTotal": 0 }},
            "files": [
                {{ "path": "a.kt", "lineRate": 1.0, "branchRate": 0.0, "lines": [{{ "lineNumber": {}, "hitCount": 1 }}] }},
                {{ "path": "a.kt", "lineRate": 1.0, "branchRate": 0.0, "lines": [{{ "lineNumber": -5, "hitCount": 1 }}] }}
            ]
        }}"#,
        MAX_LINE_NUMBER + 100
    );
    let (_, forged_snap) = omnivore_json::parse(&forged).unwrap();
    assert_eq!(forged_snap.lines_total, 0);
    assert_eq!(forged_snap.lines_covered, 0);
    assert_eq!(forged_snap.line_rate, 0.0);

    // 3. Summary-only file alongside a file with duplicate lines must not lose the report's summary totals.
    let mixed = r#"{
        "version": "0.1.0",
        "format": "omnivore",
        "project": { "id": "mixed", "name": "Mixed", "target": "JVM_UNIT" },
        "coverage": { "lineRate": 0.8, "branchRate": 0.0, "linesCovered": 80, "linesTotal": 100, "branchesCovered": 0, "branchesTotal": 0 },
        "files": [
            { "path": "summary_only.kt", "lineRate": 0.8, "branchRate": 0.0, "lines": [] },
            { "path": "with_dups.kt", "lineRate": 0.5, "branchRate": 0.0, "lines": [{ "lineNumber": 1, "hitCount": 1 }, { "lineNumber": 1, "hitCount": 2 }] }
        ]
    }"#;
    let (mixed_rep, mixed_snap) = omnivore_json::parse(mixed).unwrap();
    assert_eq!(mixed_snap.lines_total, 100);
    assert_eq!(mixed_snap.lines_covered, 80);
    let dups_file = mixed_rep
        .files
        .iter()
        .find(|f| f.path == "with_dups.kt")
        .unwrap();
    assert_eq!(dups_file.lines.len(), 1);
    assert_eq!(dups_file.lines[0].hit_count, 3);
}
