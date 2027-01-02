mod file_coverage;
mod health_page;
mod project_detail;
mod projects;

// Re-export all public handlers
pub use file_coverage::{file_coverage_page, file_source_fragment};
pub use health_page::health_page;
pub use project_detail::project_detail_page;
pub use projects::projects_page;

// -- Shared helpers used across page modules --

use omnivore_core::model::coverage::FileCoverage;

/// A node in the file tree: either a directory (with children) or a leaf file.
pub struct FileTreeNode {
    pub name: String,
    pub full_path: String,
    pub is_dir: bool,
    pub children: Vec<FileTreeNode>,
    pub line_rate: f64,
    pub branch_rate: f64,
    pub file_count: usize,
    pub line_delta: Option<f64>,
    pub branch_delta: Option<f64>,
}

/// Summary data for a single coverage series (a `target` measured by a `source`).
pub struct TargetSnapshot {
    pub target: String,
    pub label: String,
    /// Provenance — which tool produced this series (e.g. "kover").
    pub source: String,
    /// Human-friendly provenance label for the badge (e.g. "Kover"); empty for
    /// the native agent, which needs no attribution.
    pub source_label: String,
    pub line_rate: f64,
    pub branch_rate: f64,
    pub lines_covered: i64,
    pub lines_total: i64,
    pub branches_covered: i64,
    pub branches_total: i64,
    pub file_count: i64,
    pub files: Vec<FileCoverage>,
    pub file_tree: Vec<FileTreeNode>,
    pub trend: Vec<TrendEntry>,
    pub line_delta: Option<f64>,
    pub branch_delta: Option<f64>,
}

impl TargetSnapshot {
    pub fn from_snapshot(
        snap: &omnivore_core::model::coverage::CoverageSnapshot,
        prev: Option<&omnivore_core::model::coverage::CoverageSnapshot>,
        trend: Vec<TrendEntry>,
    ) -> Self {
        let files: Vec<FileCoverage> = snap
            .files_json
            .as_ref()
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();

        let prev_files: std::collections::HashMap<String, (f64, f64)> = prev
            .and_then(|p| p.files_json.as_ref())
            .and_then(|json| {
                serde_json::from_str::<Vec<omnivore_core::model::coverage::FileRateSummary>>(json)
                    .ok()
            })
            .map(|pf| {
                pf.into_iter()
                    .map(|f| (normalize_tree_path(&f.path), (f.line_rate, f.branch_rate)))
                    .collect()
            })
            .unwrap_or_default();

        let file_tree = build_file_tree(&files, &prev_files);

        let line_delta = prev.map(|p| snap.line_rate - p.line_rate);
        let branch_delta = prev.map(|p| snap.branch_rate - p.branch_rate);

        Self {
            target: snap.target.clone(),
            label: target_label(&snap.target),
            source: snap.source.clone(),
            source_label: source_label(&snap.source),
            line_rate: snap.line_rate,
            branch_rate: snap.branch_rate,
            lines_covered: snap.lines_covered,
            lines_total: snap.lines_total,
            branches_covered: snap.branches_covered,
            branches_total: snap.branches_total,
            file_count: snap.file_count,
            files,
            file_tree,
            trend,
            line_delta,
            branch_delta,
        }
    }

    /// Build a lightweight summary-only `TargetSnapshot` without loading or
    /// parsing per-file JSON (used on the home page project cards).
    pub fn from_summary(
        snap: &omnivore_core::model::coverage::SnapshotSummary,
        prev: Option<&omnivore_core::model::coverage::SnapshotSummary>,
        trend: Vec<TrendEntry>,
    ) -> Self {
        Self {
            target: snap.target.clone(),
            label: target_label(&snap.target),
            source: snap.source.clone(),
            source_label: source_label(&snap.source),
            line_rate: snap.line_rate,
            branch_rate: snap.branch_rate,
            lines_covered: snap.lines_covered,
            lines_total: snap.lines_total,
            branches_covered: snap.branches_covered,
            branches_total: snap.branches_total,
            file_count: snap.file_count,
            files: Vec::new(),
            file_tree: Vec::new(),
            trend,
            line_delta: prev.map(|p| snap.line_rate - p.line_rate),
            branch_delta: prev.map(|p| snap.branch_rate - p.branch_rate),
        }
    }
}

/// Composite summary computed from multiple targets.
pub struct CompositeSnapshot {
    pub line_rate: f64,
    pub branch_rate: f64,
    pub lines_covered: i64,
    pub lines_total: i64,
    pub branches_covered: i64,
    pub branches_total: i64,
    pub file_count: i64,
    pub line_delta: Option<f64>,
    pub branch_delta: Option<f64>,
    /// True when line totals are a real union across targets rather than a sum.
    ///
    /// False means the snapshots had no per-file data to union (retention has
    /// pruned it), so files covered by more than one target are counted twice
    /// and the figure overstates coverage breadth.
    pub lines_are_union: bool,
    /// Always false today: branch edges are summed, because the report format
    /// carries per-file branch *totals* but no per-edge identity, so one
    /// target's edges cannot be matched against another's. Where targets
    /// overlap, this over-counts.
    pub branches_are_union: bool,
}

#[derive(serde::Serialize, Clone)]
pub struct TrendEntry {
    pub line_rate: f64,
    pub branch_rate: f64,
    pub created_at: String,
}

pub struct HotspotFile {
    pub path: String,
    pub target: String,
    pub source: String,
    pub line_rate: f64,
    pub uncovered_lines: i64,
    pub total_lines: i64,
}

/// Percent-encode a string for use in a URL query parameter value.
pub fn url_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

// -- Pure functions --

pub fn fmt_pct_val(rate: f64) -> String {
    if !rate.is_finite() {
        return "0.0".to_string();
    }
    format!("{:.1}", rate.clamp(0.0, 1.0) * 100.0)
}

pub fn rate_color_with_threshold(rate: f64, threshold: f64, warn_threshold: f64) -> &'static str {
    let rate = if rate.is_finite() { rate } else { 0.0 };
    if rate >= threshold {
        "var(--green)"
    } else if rate >= warn_threshold {
        "var(--yellow)"
    } else {
        "var(--red)"
    }
}

pub fn rate_color_val(rate: f64) -> &'static str {
    rate_color_with_threshold(rate, 0.8, 0.5)
}

pub fn fmt_delta_html(delta: Option<f64>) -> String {
    match delta {
        None => String::new(),
        Some(d) if !d.is_finite() => String::new(),
        Some(d) => {
            let pct = d * 100.0;
            if pct.abs() < 0.05 {
                String::new()
            } else if pct > 0.0 {
                format!(r#"<span class="delta delta-up">(+{:.1}%)</span>"#, pct)
            } else {
                format!(r#"<span class="delta delta-down">({:.1}%)</span>"#, pct)
            }
        }
    }
}

/// Escape a string for interpolation into HTML text or a quoted attribute.
///
/// Escaping `'` alongside `"` ensures values interpolated into either single-
/// or double-quoted HTML attributes cannot break out of the attribute context.
/// Uses `&#39;` rather than `&apos;` for broad HTML compatibility.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Serialize a value as JSON that is safe to embed inside an inline
/// `<script>` block.
///
/// `serde_json` escapes quotes and backslashes but leaves `<`, `>` and `&`
/// alone, so a coverage report containing a series label with `</script><script>…`
/// would break out of the script element. HTML tokenizes `</script` before the
/// JS parser ever sees the string, so this has to be fixed at serialization
/// time. `<` and friends are valid JSON escapes that decode back to the
/// original characters, so the embedded value is unchanged.
///
/// U+2028/U+2029 are escaped too: they terminate a line in JavaScript but not
/// in JSON.
pub fn json_for_script<T: serde::Serialize>(value: &T, fallback: &str) -> String {
    let raw = match serde_json::to_string(value) {
        Ok(raw) => raw,
        Err(_) => return fallback.to_string(),
    };

    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(c),
        }
    }
    out
}

fn target_label(target: &str) -> String {
    match target {
        "JVM_UNIT" | "JvmUnit" => "Unit Tests".to_string(),
        "ANDROID_INSTRUMENTED" | "AndroidInstrumented" => "Instrumented Tests".to_string(),
        "IOS_UNIT" | "IosUnit" => "iOS Unit Tests".to_string(),
        "KOTLIN_NATIVE" | "KotlinNative" => "Kotlin/Native Tests".to_string(),
        "COMPOSITE" | "Composite" => "Composite".to_string(),
        "RUST_LLVM_COV" | "RustLlvmCov" => "Rust (llvm-cov)".to_string(),
        "GO_COVER" | "GoCover" => "Go".to_string(),
        "PYTHON_COVERAGE" | "PythonCoverage" => "Python".to_string(),
        "LCOV" | "Lcov" => "lcov".to_string(),
        "COBERTURA" | "Cobertura" => "Cobertura".to_string(),
        other => other.to_string(),
    }
}

/// Human-friendly provenance label for a `source`. Returns an empty string for
/// the native Omnivore agent (which is the implicit default and needs no badge).
fn source_label(source: &str) -> String {
    match source {
        "omnivore-agent" | "" => String::new(),
        "kover" => "Kover".to_string(),
        "jacoco" => "JaCoCo".to_string(),
        "llvm-cov" => "llvm-cov".to_string(),
        "lcov" => "lcov".to_string(),
        "go" => "Go".to_string(),
        "python-coverage" => "coverage.py".to_string(),
        "cobertura" => "Cobertura".to_string(),
        other => other.to_string(),
    }
}

/// Combine several target snapshots into a single "all tests" view.
///
/// Coverage targets overlap: the same source file is typically exercised by
/// both unit and instrumented tests. Summing each target's totals therefore
/// counts shared files twice and answers the wrong question — it yields a
/// weighted average of the targets rather than "what did all the tests, taken
/// together, cover?".
///
/// The union is computed from per-line data instead: a line counts as covered
/// if *any* target hit it, and each distinct file contributes its lines once.
/// That is the number users read the composite row as meaning.
///
/// Branch edges cannot be unioned this way — the report carries per-file totals
/// but not per-edge identity, so there is no way to tell one target's edge from
/// another's. They are summed, which is correct only when targets do not
/// overlap; [`CompositeSnapshot::branches_are_union`] records that so the UI can
/// mark it.
pub fn compute_composite(targets: &[TargetSnapshot]) -> Option<CompositeSnapshot> {
    if targets.len() < 2 {
        return None;
    }

    // A target contributes to the union only if it carries per-line data. One
    // pruned by retention, or from a format that reports per-file rates only,
    // has file entries with no lines and is counted from its summary instead.
    let has_lines = |t: &TargetSnapshot| t.files.iter().any(|f| !f.lines.is_empty());

    // Normalize Windows separators and leading "./" so cross-platform targets
    // union identical files without allocating for already-clean POSIX paths.
    fn normalize_composite_path(path: &str) -> std::borrow::Cow<'_, str> {
        let trimmed = path.trim_start_matches("./");
        if trimmed.contains('\\') {
            std::borrow::Cow::Owned(
                trimmed
                    .replace('\\', "/")
                    .trim_start_matches("./")
                    .to_string(),
            )
        } else {
            std::borrow::Cow::Borrowed(trimmed)
        }
    }

    // path -> line number -> covered by any target
    let mut union: std::collections::HashMap<
        std::borrow::Cow<'_, str>,
        std::collections::HashMap<i32, bool>,
    > = std::collections::HashMap::new();
    for target in targets.iter().filter(|t| has_lines(t)) {
        for file in &target.files {
            let key = normalize_composite_path(&file.path);
            let lines = union.entry(key).or_default();
            for line in &file.lines {
                let entry = lines.entry(line.line_number).or_insert(false);
                *entry |= line.hit_count > 0;
            }
        }
    }

    let have_file_data = !union.is_empty();
    let (lines_covered, lines_total, file_count) = if have_file_data {
        let total: i64 = union
            .values()
            .map(|l| l.len() as i64)
            .fold(0i64, i64::saturating_add);
        let covered: i64 = union
            .values()
            .map(|l| l.values().filter(|hit| **hit).count() as i64)
            .fold(0i64, i64::saturating_add);
        // A target whose file data was pruned by retention has nothing to
        // union; add its summary totals rather than dropping it entirely.
        let pruned = targets.iter().filter(|t| !has_lines(t));
        let (p_covered, p_total, p_files) = pruned.fold((0i64, 0i64, 0i64), |acc, t| {
            (
                acc.0.saturating_add(t.lines_covered),
                acc.1.saturating_add(t.lines_total),
                acc.2.saturating_add(t.file_count),
            )
        });
        (
            covered.saturating_add(p_covered),
            total.saturating_add(p_total),
            (union.len() as i64).saturating_add(p_files),
        )
    } else {
        // Summary-only snapshots (file data pruned by retention) have no lines
        // to union, so fall back to summing. Over-counting a pruned historical
        // snapshot is better than showing nothing.
        (
            targets
                .iter()
                .map(|t| t.lines_covered)
                .fold(0i64, i64::saturating_add),
            targets
                .iter()
                .map(|t| t.lines_total)
                .fold(0i64, i64::saturating_add),
            targets
                .iter()
                .map(|t| t.file_count)
                .fold(0i64, i64::saturating_add),
        )
    };

    let branches_covered: i64 = targets
        .iter()
        .map(|t| t.branches_covered)
        .fold(0i64, i64::saturating_add);
    let branches_total: i64 = targets
        .iter()
        .map(|t| t.branches_total)
        .fold(0i64, i64::saturating_add);
    let line_rate = if lines_total > 0 {
        lines_covered as f64 / lines_total as f64
    } else {
        0.0
    };
    let branch_rate = if branches_total > 0 {
        branches_covered as f64 / branches_total as f64
    } else {
        0.0
    };

    let lines_are_union = have_file_data && targets.iter().all(has_lines);

    // The previous composite can only be reconstructed by summing per-target
    // totals; the previous run's per-line data isn't available to union. So
    // whenever any target was unioned (`have_file_data`, including the hybrid
    // case alongside a pruned target), subtracting a pure-summed previous rate
    // would report movement where there was none — leave the line delta out.
    let line_delta = if !have_file_data && targets.iter().all(|t| t.line_delta.is_some()) {
        let prev_line_rate = targets
            .iter()
            .map(|t| {
                let prev_covered =
                    t.lines_covered as f64 - t.line_delta.unwrap() * t.lines_total as f64;
                (prev_covered, t.lines_total as f64)
            })
            .fold((0.0, 0.0), |acc, (c, t)| (acc.0 + c, acc.1 + t));
        if prev_line_rate.1 > 0.0 {
            let delta = line_rate - prev_line_rate.0 / prev_line_rate.1;
            delta.is_finite().then_some(delta)
        } else {
            None
        }
    } else {
        None
    };

    let branch_delta = if targets.iter().all(|t| t.branch_delta.is_some()) {
        let prev_branch_rate = targets
            .iter()
            .map(|t| {
                let prev_covered =
                    t.branches_covered as f64 - t.branch_delta.unwrap() * t.branches_total as f64;
                (prev_covered, t.branches_total as f64)
            })
            .fold((0.0, 0.0), |acc, (c, t)| (acc.0 + c, acc.1 + t));
        if prev_branch_rate.1 > 0.0 {
            let delta = branch_rate - prev_branch_rate.0 / prev_branch_rate.1;
            delta.is_finite().then_some(delta)
        } else {
            None
        }
    } else {
        None
    };

    Some(CompositeSnapshot {
        line_rate,
        branch_rate,
        lines_covered,
        lines_total,
        branches_covered,
        branches_total,
        file_count,
        line_delta,
        branch_delta,
        lines_are_union,
        branches_are_union: false,
    })
}

// -- File tree building --

fn sanitize_rate(r: f64) -> f64 {
    if r.is_finite() {
        r.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Maximum directory depth preserved in the UI file tree. Pathological inputs
/// deeper than this fold remaining parent directories into a single segment so
/// neither tree building nor HTML rendering can produce excessive nesting.
const MAX_TREE_DEPTH: usize = 64;

/// Split a file path into non-empty path segments, normalizing Windows
/// backslashes and skipping empty/`"."` segments so leading slashes, `//`, or
/// trailing slashes can never cause infinite recursion or empty directory nodes.
fn path_segments(path: &str) -> Vec<std::borrow::Cow<'_, str>> {
    let raw: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();
    if raw.len() <= MAX_TREE_DEPTH + 1 {
        return raw.into_iter().map(std::borrow::Cow::Borrowed).collect();
    }
    let last = *raw.last().expect("non-empty");
    let mut folded: Vec<std::borrow::Cow<'_, str>> = raw[..MAX_TREE_DEPTH - 1]
        .iter()
        .map(|s| std::borrow::Cow::Borrowed(*s))
        .collect();
    folded.push(std::borrow::Cow::Owned(
        raw[MAX_TREE_DEPTH - 1..raw.len() - 1].join("/"),
    ));
    folded.push(std::borrow::Cow::Borrowed(last));
    folded
}

fn normalize_tree_path(path: &str) -> String {
    path.split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Default)]
struct DirTrie<'a> {
    subdirs: std::collections::BTreeMap<String, DirTrie<'a>>,
    leaves: Vec<(String, String, &'a FileCoverage)>,
}

#[derive(Default, Clone, Copy)]
struct DirAgg {
    lines_covered: i64,
    lines_total: i64,
    branches_covered: i64,
    branches_total: i64,
    fallback_branch_rate_sum: f64,
    has_positive_branch_rate: bool,
    file_count: usize,
    // Weighted delta accumulators (only over files with >0 lines / >0 branches).
    line_delta_weighted: f64,
    line_delta_weight: f64,
    branch_delta_weighted: f64,
    branch_delta_weight: f64,
    // Unweighted fallback accumulators used only when every file in the
    // directory has 0 lines / 0 branches (e.g. legacy rate-only snapshots).
    fallback_line_delta_sum: f64,
    fallback_line_delta_count: usize,
    fallback_branch_delta_sum: f64,
    fallback_branch_delta_count: usize,
}

impl DirAgg {
    fn merge(&mut self, other: DirAgg) {
        self.lines_covered = self.lines_covered.saturating_add(other.lines_covered);
        self.lines_total = self.lines_total.saturating_add(other.lines_total);
        self.branches_covered = self.branches_covered.saturating_add(other.branches_covered);
        self.branches_total = self.branches_total.saturating_add(other.branches_total);
        self.fallback_branch_rate_sum += other.fallback_branch_rate_sum;
        self.has_positive_branch_rate |= other.has_positive_branch_rate;
        self.file_count = self.file_count.saturating_add(other.file_count);
        self.line_delta_weighted += other.line_delta_weighted;
        self.line_delta_weight += other.line_delta_weight;
        self.branch_delta_weighted += other.branch_delta_weighted;
        self.branch_delta_weight += other.branch_delta_weight;
        self.fallback_line_delta_sum += other.fallback_line_delta_sum;
        self.fallback_line_delta_count = self
            .fallback_line_delta_count
            .saturating_add(other.fallback_line_delta_count);
        self.fallback_branch_delta_sum += other.fallback_branch_delta_sum;
        self.fallback_branch_delta_count = self
            .fallback_branch_delta_count
            .saturating_add(other.fallback_branch_delta_count);
    }
}

pub fn build_file_tree(
    files: &[FileCoverage],
    prev_rates: &std::collections::HashMap<String, (f64, f64)>,
) -> Vec<FileTreeNode> {
    let mut root = DirTrie::default();
    let mut seen_paths = std::collections::HashSet::with_capacity(files.len());

    for f in files {
        let segs = path_segments(&f.path);
        if segs.is_empty() {
            continue;
        }
        // Deduplicate identical normalized paths so duplicate entries in a
        // snapshot are not double-counted in directory totals.
        let norm_key = normalize_tree_path(&f.path);
        if !seen_paths.insert(norm_key.clone()) {
            continue;
        }

        let (file_name, dir_segs) = segs.split_last().expect("non-empty segments");
        let mut cursor = &mut root;
        for seg in dir_segs {
            cursor = cursor.subdirs.entry(seg.as_ref().to_string()).or_default();
        }
        cursor
            .leaves
            .push((file_name.as_ref().to_string(), norm_key, f));
    }

    let mut nodes = Vec::with_capacity(root.subdirs.len() + root.leaves.len());
    for (dir_name, sub) in root.subdirs {
        let (node, _) = finalize_dir_node_iterative(dir_name, "", sub, prev_rates);
        nodes.push(node);
    }
    root.leaves.sort_by(|a, b| a.0.cmp(&b.0));
    for (file_name, norm_key, f) in root.leaves {
        let (node, _) = make_leaf_node(file_name, &norm_key, f, prev_rates);
        nodes.push(node);
    }
    nodes
}

fn make_leaf_node(
    file_name: String,
    norm_key: &str,
    f: &FileCoverage,
    prev_rates: &std::collections::HashMap<String, (f64, f64)>,
) -> (FileTreeNode, DirAgg) {
    let line_rate = sanitize_rate(f.line_rate);
    let branch_rate = sanitize_rate(f.branch_rate);
    let prev = prev_rates.get(norm_key).or_else(|| prev_rates.get(&f.path));
    let line_delta = prev
        .map(|(lr, _)| line_rate - sanitize_rate(*lr))
        .filter(|d| d.is_finite());
    let branch_delta = prev
        .map(|(_, br)| branch_rate - sanitize_rate(*br))
        .filter(|d| d.is_finite());

    let lines_total = f.lines.len() as i64;
    let lines_covered = f.lines.iter().filter(|l| l.hit_count > 0).count() as i64;
    let branches_covered = f.branches_covered.max(0);
    let branches_total = f.branches_total.max(0);

    let mut agg = DirAgg {
        lines_covered,
        lines_total,
        branches_covered,
        branches_total,
        fallback_branch_rate_sum: branch_rate,
        has_positive_branch_rate: branch_rate > 0.0,
        file_count: 1,
        ..DirAgg::default()
    };

    if let Some(d) = line_delta {
        if lines_total > 0 {
            let w = lines_total as f64;
            agg.line_delta_weighted = d * w;
            agg.line_delta_weight = w;
        }
        agg.fallback_line_delta_sum = d;
        agg.fallback_line_delta_count = 1;
    }
    if let Some(d) = branch_delta {
        if branches_total > 0 {
            let w = branches_total as f64;
            agg.branch_delta_weighted = d * w;
            agg.branch_delta_weight = w;
        }
        agg.fallback_branch_delta_sum = d;
        agg.fallback_branch_delta_count = 1;
    }

    let node = FileTreeNode {
        name: file_name,
        full_path: f.path.clone(),
        is_dir: false,
        children: vec![],
        line_rate,
        branch_rate,
        file_count: 1,
        line_delta,
        branch_delta,
    };

    (node, agg)
}

struct DirFrame<'a> {
    dir_name: String,
    full_dir: String,
    remaining_subdirs: std::collections::btree_map::IntoIter<String, DirTrie<'a>>,
    leaves: Vec<(String, String, &'a FileCoverage)>,
    children: Vec<FileTreeNode>,
    agg: DirAgg,
}

fn collapse_dir_frame<'a>(
    mut dir_name: String,
    parent_path: &str,
    mut trie: DirTrie<'a>,
) -> DirFrame<'a> {
    // Collapse single-child directory chains iteratively (e.g. `src/main/kotlin`).
    while trie.subdirs.len() == 1 && trie.leaves.is_empty() {
        let (sub_name, sub_trie) = trie.subdirs.into_iter().next().unwrap();
        dir_name.push('/');
        dir_name.push_str(&sub_name);
        trie = sub_trie;
    }

    let full_dir = if parent_path.is_empty() {
        dir_name.clone()
    } else {
        format!("{parent_path}/{dir_name}")
    };

    let cap = trie.subdirs.len() + trie.leaves.len();
    DirFrame {
        dir_name,
        full_dir,
        remaining_subdirs: trie.subdirs.into_iter(),
        leaves: trie.leaves,
        children: Vec::with_capacity(cap),
        agg: DirAgg::default(),
    }
}

/// Finalize a directory trie into a [`FileTreeNode`] using an explicit heap
/// stack so even deeply branching comb structures (`a/x`, `a/a/x`, …) can never
/// overflow a Tokio worker thread's call stack.
fn finalize_dir_node_iterative(
    dir_name: String,
    parent_path: &str,
    trie: DirTrie<'_>,
    prev_rates: &std::collections::HashMap<String, (f64, f64)>,
) -> (FileTreeNode, DirAgg) {
    let mut stack = vec![collapse_dir_frame(dir_name, parent_path, trie)];

    loop {
        let next_child = stack.last_mut().and_then(|frame| {
            frame
                .remaining_subdirs
                .next()
                .map(|(sub_name, sub_trie)| (sub_name, sub_trie, frame.full_dir.clone()))
        });

        if let Some((sub_name, sub_trie, parent_full_dir)) = next_child {
            stack.push(collapse_dir_frame(sub_name, &parent_full_dir, sub_trie));
            continue;
        }

        let mut frame = stack.pop().expect("non-empty dir frame stack");
        frame.leaves.sort_by(|a, b| a.0.cmp(&b.0));
        for (file_name, norm_key, f) in frame.leaves {
            let (leaf_node, leaf_agg) = make_leaf_node(file_name, &norm_key, f, prev_rates);
            frame.agg.merge(leaf_agg);
            frame.children.push(leaf_node);
        }

        let agg = frame.agg;
        let line_rate = if agg.lines_total > 0 {
            agg.lines_covered as f64 / agg.lines_total as f64
        } else {
            0.0
        };

        // Weight branch coverage by the number of branches, not by the number of
        // files. Reports produced before per-file branch counts existed carry no
        // totals; there the unweighted mean is the only thing available, so fall
        // back to it rather than showing 0%.
        let branch_rate = if agg.branches_total > 0 {
            agg.branches_covered as f64 / agg.branches_total as f64
        } else if agg.has_positive_branch_rate && agg.file_count > 0 {
            agg.fallback_branch_rate_sum / agg.file_count as f64
        } else {
            0.0
        };

        let line_delta = if agg.line_delta_weight > 0.0 {
            Some(agg.line_delta_weighted / agg.line_delta_weight)
        } else if agg.lines_total == 0 && agg.fallback_line_delta_count > 0 {
            Some(agg.fallback_line_delta_sum / agg.fallback_line_delta_count as f64)
        } else {
            None
        }
        .filter(|d| d.is_finite());

        let branch_delta = if agg.branch_delta_weight > 0.0 {
            Some(agg.branch_delta_weighted / agg.branch_delta_weight)
        } else if agg.branches_total == 0 && agg.fallback_branch_delta_count > 0 {
            Some(agg.fallback_branch_delta_sum / agg.fallback_branch_delta_count as f64)
        } else {
            None
        }
        .filter(|d| d.is_finite());

        let node = FileTreeNode {
            name: frame.dir_name,
            full_path: frame.full_dir,
            is_dir: true,
            children: frame.children,
            line_rate: sanitize_rate(line_rate),
            branch_rate: sanitize_rate(branch_rate),
            file_count: agg.file_count,
            line_delta,
            branch_delta,
        };

        if let Some(parent) = stack.last_mut() {
            parent.agg.merge(agg);
            parent.children.push(node);
        } else {
            return (node, agg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnivore_core::model::coverage::LineCoverage;

    fn file(path: &str, br_cov: i64, br_tot: i64, lines: &[(i32, i64)]) -> FileCoverage {
        FileCoverage {
            path: path.to_string(),
            line_rate: 0.0,
            branch_rate: if br_tot > 0 {
                br_cov as f64 / br_tot as f64
            } else {
                0.0
            },
            lines: lines
                .iter()
                .map(|(n, h)| LineCoverage {
                    line_number: *n,
                    hit_count: *h,
                })
                .collect(),
            branches_covered: br_cov,
            branches_total: br_tot,
            source_content: None,
        }
    }

    /// A directory's branch rate must be covered/total across its files, not
    /// the mean of their rates — otherwise a 2-branch file counts as much as a
    /// 200-branch one.
    #[test]
    fn directory_branch_rate_is_weighted_by_branch_count() {
        let files = vec![
            file("pkg/Tiny.kt", 2, 2, &[(1, 1)]),
            file("pkg/Big.kt", 0, 200, &[(1, 0)]),
        ];
        let tree = build_file_tree(&files, &std::collections::HashMap::new());
        let dir = tree
            .iter()
            .find(|n| n.is_dir)
            .expect("expected a pkg/ directory node");

        // Weighted: 2/202 ≈ 0.0099. The unweighted mean would be 0.5.
        assert!(
            (dir.branch_rate - 2.0 / 202.0).abs() < 1e-9,
            "expected weighted branch rate ~0.0099, got {}",
            dir.branch_rate
        );
    }

    /// Files carrying no branch counts fall back to the mean, so reports from
    /// producers predating per-file counts still render something sensible.
    #[test]
    fn directory_branch_rate_falls_back_when_counts_are_absent() {
        let mut a = file("pkg/A.kt", 0, 0, &[(1, 1)]);
        let mut b = file("pkg/B.kt", 0, 0, &[(1, 0)]);
        a.branch_rate = 1.0;
        b.branch_rate = 0.0;

        let tree = build_file_tree(&[a, b], &std::collections::HashMap::new());
        let dir = tree.iter().find(|n| n.is_dir).unwrap();
        assert!(
            (dir.branch_rate - 0.5).abs() < 1e-9,
            "got {}",
            dir.branch_rate
        );
    }

    /// A branchless file must report 0, not 1.0 — "100% of no branches" used to
    /// inflate every aggregate it appeared in.
    #[test]
    fn branchless_files_contribute_zero_not_full_coverage() {
        let files = vec![file("pkg/Straight.kt", 0, 0, &[(1, 1), (2, 1)])];
        let tree = build_file_tree(&files, &std::collections::HashMap::new());
        let node = &tree[0];
        assert_eq!(node.branch_rate, 0.0);
    }

    fn target(name: &str, files: Vec<FileCoverage>) -> TargetSnapshot {
        let file_tree = build_file_tree(&files, &std::collections::HashMap::new());
        TargetSnapshot {
            target: name.to_string(),
            label: name.to_string(),
            source: "omnivore-agent".to_string(),
            source_label: String::new(),
            line_rate: 0.0,
            branch_rate: 0.0,
            lines_covered: files
                .iter()
                .map(|f| f.lines.iter().filter(|l| l.hit_count > 0).count() as i64)
                .sum(),
            lines_total: files.iter().map(|f| f.lines.len() as i64).sum(),
            branches_covered: files.iter().map(|f| f.branches_covered).sum(),
            branches_total: files.iter().map(|f| f.branches_total).sum(),
            file_count: files.len() as i64,
            files,
            file_tree,
            trend: vec![],
            line_delta: None,
            branch_delta: None,
        }
    }

    /// The same file exercised by two targets must be counted once.
    #[test]
    fn composite_unions_shared_files() {
        let unit = target(
            "JVM_UNIT",
            vec![file(
                "pkg/Shared.kt",
                0,
                0,
                &[(1, 1), (2, 0), (3, 0), (4, 0)],
            )],
        );
        let instrumented = target(
            "ANDROID_INSTRUMENTED",
            vec![file(
                "pkg/Shared.kt",
                0,
                0,
                &[(1, 0), (2, 1), (3, 0), (4, 0)],
            )],
        );

        let composite = compute_composite(&[unit, instrumented]).expect("two targets");

        assert_eq!(composite.lines_total, 4, "the file has 4 lines, not 8");
        assert_eq!(
            composite.lines_covered, 2,
            "lines 1 and 2 were covered between them"
        );
        assert_eq!(composite.file_count, 1, "one distinct file");
        assert!(composite.lines_are_union);
    }

    /// File entries without per-line data (per-file rates only) count as a
    /// summary, not as an empty contribution to the union.
    #[test]
    fn composite_counts_lineless_files_from_the_summary() {
        let unit = target("JVM_UNIT", vec![file("pkg/A.kt", 0, 0, &[(1, 1), (2, 0)])]);
        let mut rates_only = target("ANDROID_INSTRUMENTED", vec![file("pkg/B.kt", 0, 0, &[])]);
        rates_only.lines_total = 10;
        rates_only.lines_covered = 4;
        rates_only.file_count = 1;

        let composite = compute_composite(&[unit, rates_only]).unwrap();
        assert_eq!(composite.lines_total, 12);
        assert_eq!(composite.lines_covered, 5);
        assert_eq!(composite.file_count, 2);
        assert!(!composite.lines_are_union);
    }

    /// A union rate minus a summed previous rate is not a delta: with overlap
    /// it reports change where there was none, so it is left out.
    #[test]
    fn composite_omits_line_delta_for_a_union() {
        let shared = || vec![file("pkg/Shared.kt", 0, 0, &[(1, 1), (2, 0)])];
        let mut unit = target("JVM_UNIT", shared());
        let mut instrumented = target("ANDROID_INSTRUMENTED", shared());
        unit.line_delta = Some(0.0);
        instrumented.line_delta = Some(0.0);

        let composite = compute_composite(&[unit, instrumented]).unwrap();
        assert!(composite.lines_are_union);
        assert_eq!(composite.line_delta, None);
    }

    /// Distinct files across targets still add up.
    #[test]
    fn composite_sums_distinct_files() {
        let unit = target("JVM_UNIT", vec![file("pkg/A.kt", 0, 0, &[(1, 1), (2, 1)])]);
        let instrumented = target(
            "ANDROID_INSTRUMENTED",
            vec![file("pkg/B.kt", 0, 0, &[(1, 1), (2, 0)])],
        );

        let composite = compute_composite(&[unit, instrumented]).unwrap();
        assert_eq!(composite.lines_total, 4);
        assert_eq!(composite.lines_covered, 3);
        assert_eq!(composite.file_count, 2);
    }

    /// With file data pruned by retention there is nothing to union, so fall
    /// back to summing rather than reporting nothing.
    #[test]
    fn composite_falls_back_to_sums_without_file_data() {
        let mut a = target("JVM_UNIT", vec![]);
        let mut b = target("ANDROID_INSTRUMENTED", vec![]);
        a.lines_total = 10;
        a.lines_covered = 5;
        b.lines_total = 20;
        b.lines_covered = 10;

        let composite = compute_composite(&[a, b]).unwrap();
        assert_eq!(composite.lines_total, 30);
        assert_eq!(composite.lines_covered, 15);
        assert!(
            !composite.lines_are_union,
            "should be flagged as a sum, not a union"
        );
    }

    /// One target with file data and one pruned to a summary: the pruned
    /// target's totals still count, and the result is not a pure union.
    #[test]
    fn composite_keeps_pruned_targets_alongside_file_data() {
        let unit = target("JVM_UNIT", vec![file("pkg/A.kt", 0, 0, &[(1, 1), (2, 0)])]);
        let mut pruned = target("ANDROID_INSTRUMENTED", vec![]);
        pruned.lines_total = 10;
        pruned.lines_covered = 4;
        pruned.file_count = 3;

        let composite = compute_composite(&[unit, pruned]).unwrap();
        assert_eq!(composite.lines_total, 12);
        assert_eq!(composite.lines_covered, 5);
        assert_eq!(composite.file_count, 4);
        assert!(
            !composite.lines_are_union,
            "partly summed, so not a pure union"
        );
    }

    #[test]
    fn html_escape_covers_both_quote_styles() {
        assert_eq!(html_escape(r#"a'b"c"#), "a&#39;b&quot;c");
        assert_eq!(html_escape("<script>"), "&lt;script&gt;");
    }

    #[test]
    fn json_for_script_cannot_close_a_script_element() {
        let value = serde_json::json!({"name": "</script><script>alert(1)</script>"});
        let encoded = json_for_script(&value, "{}");
        assert!(!encoded.contains("</script"), "encoded: {encoded}");
        assert!(encoded.contains("\\u003c"));
    }
}
