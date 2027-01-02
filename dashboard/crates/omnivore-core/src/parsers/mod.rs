pub mod cobertura_xml;
pub mod go_coverprofile;
pub mod jacoco_xml;
pub mod lcov;
pub mod llvm_cov;
pub mod omnivore_json;
pub mod python_coverage;

use thiserror::Error;

/// Ceiling on the total number of covered line records accepted in any single
/// coverage report across all parsers, preventing memory/SQLite amplification.
pub const MAX_TOTAL_LINES: usize = 2_000_000;

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("Invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Invalid Omnivore JSON: {0}")]
    Omnivore(String),
    #[error("Invalid lcov: {0}")]
    Lcov(String),
    #[error("Invalid llvm-cov export: {0}")]
    LlvmCov(String),
    #[error("Invalid Go coverprofile: {0}")]
    GoCoverprofile(String),
    #[error("Invalid Python coverage.py JSON: {0}")]
    PythonCoverage(String),
    #[error("Invalid JaCoCo/Kover XML: {0}")]
    Jacoco(String),
    #[error("Invalid Cobertura XML: {0}")]
    Cobertura(String),
    #[error("Unknown format")]
    UnknownFormat,
}

/// Normalize a report file path: trim surrounding whitespace, convert Windows
/// backslashes to `/`, and strip repeated leading `./` prefixes without
/// stripping dotfiles such as `.github/workflows/ci.yml`.
pub(crate) fn normalize_report_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.to_string()
}

/// Metadata that formats without embedded project info (lcov, llvm-cov, Go,
/// Python, JaCoCo/Kover XML, Cobertura XML) need supplied externally — mapped
/// from the ingest endpoint's query parameters. Shared by every parser so
/// adding a format never means redeclaring the same struct.
#[derive(Debug, Clone, Default)]
pub struct IngestMeta {
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
    pub target: Option<String>,
}

/// Supported coverage report formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageFormat {
    Omnivore,
    Lcov,
    LlvmCov,
    GoCoverprofile,
    PythonCoverage,
    /// JaCoCo-compatible XML — produced by JaCoCo directly and by Kover's
    /// `koverXmlReport` task. The `Jacoco`/`Kover` variants share one parser and
    /// differ only in the recorded provenance (`source`).
    Jacoco,
    Kover,
    /// Cobertura XML — produced by pytest-cov, Jest/Istanbul, Coverlet (.NET),
    /// cargo-tarpaulin, gocover-cobertura, SimpleCov, and PHPUnit.
    Cobertura,
}

impl CoverageFormat {
    /// Parse a format string (case-insensitive).
    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "omnivore" => Some(Self::Omnivore),
            "lcov" => Some(Self::Lcov),
            "llvm-cov" | "llvm_cov" | "llvmcov" => Some(Self::LlvmCov),
            "go" | "go-coverprofile" | "go_coverprofile" | "coverprofile" => {
                Some(Self::GoCoverprofile)
            }
            "python" | "python-coverage" | "python_coverage" | "coveragepy" | "coverage.py" => {
                Some(Self::PythonCoverage)
            }
            "kover" => Some(Self::Kover),
            "jacoco" | "jacoco-xml" | "jacoco_xml" => Some(Self::Jacoco),
            "cobertura" | "cobertura-xml" | "cobertura_xml" => Some(Self::Cobertura),
            _ => None,
        }
    }

    /// Canonical provenance (`source`) recorded for reports of this format.
    pub fn source(&self) -> &'static str {
        use crate::model::coverage::source;
        match self {
            Self::Omnivore => source::OMNIVORE_AGENT,
            Self::Lcov => source::LCOV,
            Self::LlvmCov => source::LLVM_COV,
            Self::GoCoverprofile => source::GO,
            Self::PythonCoverage => source::PYTHON_COVERAGE,
            Self::Jacoco => source::JACOCO,
            Self::Kover => source::KOVER,
            Self::Cobertura => source::COBERTURA,
        }
    }

    /// Auto-detect format from content.
    pub fn detect(content: &str) -> Option<Self> {
        let trimmed = content.trim_start_matches('\u{feff}').trim();
        if trimmed.starts_with('{') {
            // Fast path: check unambiguous format markers in the leading and
            // trailing 16 KiB windows (`llvm-cov --json` writes `"type"` at
            // EOF). Never let the weak legacy `"coverage"+"files"` heuristic
            // short-circuit before strong markers are checked across the whole
            // document.
            const WINDOW: usize = 16 * 1024;
            let head = prefix_window(trimmed, WINDOW);
            if let Some(fmt) = detect_strong_json_markers(head) {
                return Some(fmt);
            }
            if trimmed.len() > head.len() {
                let tail = suffix_window(trimmed, WINDOW);
                if let Some(fmt) = detect_strong_json_markers(tail) {
                    return Some(fmt);
                }
                if let Some(fmt) = detect_strong_json_markers(trimmed) {
                    return Some(fmt);
                }
            }
            // Weak fallback for older Omnivore JSON payloads without `"format"`.
            if trimmed.contains("\"coverage\"") && trimmed.contains("\"files\"") {
                return Some(Self::Omnivore);
            }
            None
        } else if trimmed.starts_with("TN:") || trimmed.starts_with("SF:") {
            Some(Self::Lcov)
        } else if trimmed.starts_with("mode:") {
            Some(Self::GoCoverprofile)
        } else if let Some(root) = xml_root_element(trimmed) {
            if starts_with_xml_tag(root, "report") {
                // JaCoCo and Kover XML are structurally identical, so detection can't
                // tell them apart — default provenance to plain JaCoCo. Callers who
                // want the report attributed to Kover pass `?format=kover` explicitly.
                Some(Self::Jacoco)
            } else if starts_with_xml_tag(root, "coverage") {
                Some(Self::Cobertura)
            } else {
                None
            }
        } else {
            None
        }
    }
}

fn detect_strong_json_markers(s: &str) -> Option<CoverageFormat> {
    if s.contains("\"format\"") && s.contains("\"omnivore\"") {
        Some(CoverageFormat::Omnivore)
    } else if s.contains("\"type\"") && s.contains("llvm.coverage") {
        Some(CoverageFormat::LlvmCov)
    } else if s.contains("\"executed_lines\"") && s.contains("\"num_statements\"") {
        Some(CoverageFormat::PythonCoverage)
    } else {
        None
    }
}

fn prefix_window(s: &str, max_bytes: usize) -> &str {
    let mut len = s.len().min(max_bytes);
    while len > 0 && !s.is_char_boundary(len) {
        len -= 1;
    }
    &s[..len]
}

fn suffix_window(s: &str, max_bytes: usize) -> &str {
    let mut start = s.len().saturating_sub(max_bytes);
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn starts_with_xml_tag(s: &str, tag: &str) -> bool {
    let Some(rest) = s.strip_prefix('<').and_then(|r| r.strip_prefix(tag)) else {
        return false;
    };
    rest.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
}

/// Strip leading UTF-8 BOM, XML declarations, comments, and DOCTYPE prologs and
/// return the root element slice if the input starts with XML markup.
fn xml_root_element(trimmed: &str) -> Option<&str> {
    let trimmed = trimmed.trim_start_matches('\u{feff}').trim_start();
    if !trimmed.starts_with('<') {
        return None;
    }
    Some(strip_xml_prolog(trimmed))
}

/// Compute a safe coverage ratio in `0.0..=1.0`, returning `0.0` when `total <= 0`.
pub(crate) fn safe_ratio(covered: i64, total: i64) -> f64 {
    if total > 0 {
        (covered.clamp(0, total) as f64) / (total as f64)
    } else {
        0.0
    }
}

/// Strip leading UTF-8 BOM, XML declarations (`<?...?>`), comments (`<!--...-->`),
/// and `<!DOCTYPE ...>` (including optional internal DTD subsets `[...]`) so XML
/// deserializers receive only the root element.
pub(crate) fn strip_xml_prolog(xml: &str) -> &str {
    let mut s = xml.trim_start_matches('\u{feff}').trim_start();
    loop {
        if let Some(rest) = s.strip_prefix("<?") {
            match rest.find("?>") {
                Some(idx) => s = rest[idx + 2..].trim_start(),
                None => break,
            }
        } else if let Some(rest) = s.strip_prefix("<!--") {
            match rest.find("-->") {
                Some(idx) => s = rest[idx + 3..].trim_start(),
                None => break,
            }
        } else if let Some(rest) = s.strip_prefix("<!DOCTYPE") {
            // Handle optional internal DTD subset `<!DOCTYPE foo [ <!ENTITY ...> ]>`
            // without stopping early on the `>` inside the bracketed subset or
            // letting apostrophes/brackets inside DTD comments confuse quote state.
            let bytes = rest.as_bytes();
            let mut in_subset = false;
            let mut in_quote: Option<u8> = None;
            let mut end_idx = None;
            let mut i = 0;
            while i < bytes.len() {
                if let Some(q) = in_quote {
                    if bytes[i] == q {
                        in_quote = None;
                    }
                    i += 1;
                    continue;
                }
                if in_subset && bytes[i..].starts_with(b"<!--") {
                    if let Some(rel) = rest[i + 4..].find("-->") {
                        i = i + 4 + rel + 3;
                        continue;
                    } else {
                        break;
                    }
                }
                match bytes[i] {
                    b'"' | b'\'' => in_quote = Some(bytes[i]),
                    b'[' => in_subset = true,
                    b']' => in_subset = false,
                    b'>' if !in_subset => {
                        end_idx = Some(i);
                        break;
                    }
                    _ => {}
                }
                i += 1;
            }
            match end_idx {
                Some(idx) => s = rest[idx + 1..].trim_start(),
                None => break,
            }
        } else {
            break;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_ratio_clamps_and_handles_zero_or_negative_totals() {
        assert_eq!(safe_ratio(0, 0), 0.0);
        assert_eq!(safe_ratio(5, 0), 0.0);
        assert_eq!(safe_ratio(5, -10), 0.0);
        assert_eq!(safe_ratio(-3, 10), 0.0);
        assert_eq!(safe_ratio(15, 10), 1.0);
        assert!((safe_ratio(3, 4) - 0.75).abs() < 1e-12);
    }

    #[test]
    fn strip_xml_prolog_handles_bom_comments_and_dtd_subset_with_comments() {
        let xml = "\u{feff}<?xml version=\"1.0\"?>\n<!-- outer -->\n<!DOCTYPE report [\n  <!ENTITY foo \"bar>baz\">\n  <!-- don't let ]> break quote tracking -->\n]>\n<report name=\"ok\"/>";
        assert_eq!(strip_xml_prolog(xml), "<report name=\"ok\"/>");
    }

    #[test]
    fn detect_strips_bom_across_all_formats() {
        assert_eq!(
            CoverageFormat::detect("\u{feff}TN:\nSF:src/lib.rs\nend_of_record\n"),
            Some(CoverageFormat::Lcov)
        );
        assert_eq!(
            CoverageFormat::detect("\u{feff}mode: set\npkg/a.go:1.1,2.2 1 1\n"),
            Some(CoverageFormat::GoCoverprofile)
        );
        assert_eq!(
            CoverageFormat::detect("\u{feff}<?xml version=\"1.0\"?><report name=\"a\"/>"),
            Some(CoverageFormat::Jacoco)
        );
        assert_eq!(
            CoverageFormat::detect("\u{feff}<?xml version=\"1.0\"?><coverage line-rate=\"1\"/>"),
            Some(CoverageFormat::Cobertura)
        );
    }

    #[test]
    fn detect_tail_window_avoids_priority_inversion_for_large_llvm_cov_and_python() {
        // Large llvm-cov export (>16 KiB) whose file paths contain "coverage"
        // near the start, while `"type": "llvm.coverage.json.export"` is at EOF.
        let mut llvm = String::from(
            "{\"data\":[{\"files\":[{\"filename\":\"src/coverage/a.rs\",\"segments\":[[1,1,1,true,true,false]]}",
        );
        for i in 0..400 {
            llvm.push_str(&format!(
                ",{{\"filename\":\"src/module_{i:04}/file_padding_to_exceed_16kib.rs\",\"segments\":[[1,1,1,true,true,false]]}}"
            ));
        }
        llvm.push_str("]}],\"type\":\"llvm.coverage.json.export\",\"version\":\"2.0.1\"}");
        assert!(llvm.len() > 20_000);
        assert_eq!(CoverageFormat::detect(&llvm), Some(CoverageFormat::LlvmCov));

        // Large Python coverage.py JSON where `"num_statements"` appears past 16 KiB.
        let mut py = String::from(
            "{\"meta\":{\"version\":\"7.0\"},\"files\":{\"src/coverage/big.py\":{\"executed_lines\":[",
        );
        for i in 1..4000 {
            if i > 1 {
                py.push(',');
            }
            py.push_str(&i.to_string());
        }
        py.push_str("],\"summary\":{\"num_statements\":3999}}}}");
        assert!(py.len() > 18_000);
        assert_eq!(
            CoverageFormat::detect(&py),
            Some(CoverageFormat::PythonCoverage)
        );
    }

    #[test]
    fn from_str_loose_accepts_all_aliases_and_rejects_unknown() {
        assert_eq!(
            CoverageFormat::from_str_loose("LLVM_COV"),
            Some(CoverageFormat::LlvmCov)
        );
        assert_eq!(
            CoverageFormat::from_str_loose("coverprofile"),
            Some(CoverageFormat::GoCoverprofile)
        );
        assert_eq!(
            CoverageFormat::from_str_loose("coverage.py"),
            Some(CoverageFormat::PythonCoverage)
        );
        assert_eq!(
            CoverageFormat::from_str_loose("kover"),
            Some(CoverageFormat::Kover)
        );
        assert_eq!(
            CoverageFormat::from_str_loose("cobertura-xml"),
            Some(CoverageFormat::Cobertura)
        );
        assert_eq!(CoverageFormat::from_str_loose("clover"), None);
    }
}
