use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use omnivore_core::storage::Database;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct BadgeQuery {
    /// Which metric to display: "line" (default) or "branch"
    metric: Option<String>,
    /// Optional target filter (e.g., "JVM_UNIT", "ANDROID_INSTRUMENTED")
    target: Option<String>,
    /// Optional provenance filter (e.g., "kover"), for projects that measure
    /// the same target with more than one tool.
    source: Option<String>,
}

pub async fn badge(
    State(db): State<Database>,
    Path(project_id): Path<String>,
    Query(params): Query<BadgeQuery>,
) -> Response {
    let metric = params.metric.as_deref().unwrap_or("line");

    // A badge is a single number, so it has to name a single series. With no
    // filter the previous code took the most recent row of any series, so a
    // project running both unit and instrumented tests showed whichever
    // finished last — the badge changed meaning between CI runs without
    // anything changing in the code. Prefer an unambiguous match; fall back to
    // "unknown" rather than displaying an arbitrary series as if it were the
    // project's coverage.
    let snapshot = resolve_badge_snapshot(&db, &project_id, &params).await;

    let (label, pct, color) = match snapshot {
        Some(snap) => {
            // Resolve effective thresholds for badge colors only when a snapshot exists.
            let project = db.get_project(&project_id).await.ok().flatten();
            let global = db.get_global_settings().await.unwrap_or_default();
            let line_thresh = project
                .as_ref()
                .and_then(|p| p.line_threshold)
                .unwrap_or(global.default_line_threshold);
            let branch_thresh = project
                .as_ref()
                .and_then(|p| p.branch_threshold)
                .unwrap_or(global.default_branch_threshold);
            let line_warn = project
                .as_ref()
                .and_then(|p| p.line_warn_threshold)
                .unwrap_or(global.default_line_warn_threshold);
            let branch_warn = project
                .as_ref()
                .and_then(|p| p.branch_warn_threshold)
                .unwrap_or(global.default_branch_warn_threshold);

            let (label, raw_rate, threshold, warn) = match metric {
                "branch" => (
                    "branch coverage",
                    snap.branch_rate,
                    branch_thresh,
                    branch_warn,
                ),
                _ => ("coverage", snap.line_rate, line_thresh, line_warn),
            };
            let rate = if raw_rate.is_finite() {
                raw_rate.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let pct = format!("{:.1}%", rate * 100.0);
            let color = if rate >= threshold {
                "#2ecc71"
            } else if rate >= warn {
                "#f39c12"
            } else {
                "#e74c3c"
            };
            (label, pct, color)
        }
        None => ("coverage", "unknown".to_string(), "#9e9e9e"),
    };

    let svg = render_badge(label, &pct, color);

    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "no-cache, no-store, must-revalidate"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; sandbox",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        svg,
    )
        .into_response()
}

/// Pick the single series a badge should show.
///
/// Returns `None` when the filters match no series, or match more than one and
/// the caller has not narrowed it — the badge then reads "unknown", which is
/// honest, instead of silently picking one.
async fn resolve_badge_snapshot(
    db: &Database,
    project_id: &str,
    params: &BadgeQuery,
) -> Option<omnivore_core::model::coverage::SnapshotSummary> {
    let series = db.get_series_for_project(project_id).await.ok()?;

    let wanted_target = params.target.as_deref().filter(|s| !s.is_empty());
    let wanted_source = params.source.as_deref().filter(|s| !s.is_empty());

    let matches: Vec<&(String, String)> = series
        .iter()
        .filter(|(t, s)| {
            wanted_target.is_none_or(|w| w.eq_ignore_ascii_case(t))
                && wanted_source.is_none_or(|w| w.eq_ignore_ascii_case(s))
        })
        .collect();

    let (target, source) = match matches.as_slice() {
        [only] => (&only.0, &only.1),
        _ => return None,
    };

    db.get_latest_snapshot_summary_by_series(project_id, target, source)
        .await
        .ok()
        .flatten()
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}') => {}
            c => out.push(c),
        }
    }
    out
}

fn render_badge(label: &str, value: &str, color: &str) -> String {
    // Approximate character widths for the font
    let label_width = label.chars().count() as f32 * 6.5 + 12.0;
    let value_width = value.chars().count() as f32 * 7.0 + 12.0;
    let total_width = label_width + value_width;
    let label = xml_escape(label);
    let value = xml_escape(value);
    let color = xml_escape(color);

    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{total_width}" height="20" role="img" aria-label="{label}: {value}">
  <title>{label}: {value}</title>
  <linearGradient id="s" x2="0" y2="100%">
    <stop offset="0" stop-color="#bbb" stop-opacity=".1"/>
    <stop offset="1" stop-opacity=".1"/>
  </linearGradient>
  <clipPath id="r"><rect width="{total_width}" height="20" rx="3" fill="#fff"/></clipPath>
  <g clip-path="url(#r)">
    <rect width="{label_width}" height="20" fill="#555"/>
    <rect x="{label_width}" width="{value_width}" height="20" fill="{color}"/>
    <rect width="{total_width}" height="20" fill="url(#s)"/>
  </g>
  <g fill="#fff" text-anchor="middle" font-family="Verdana,Geneva,DejaVu Sans,sans-serif" text-rendering="geometricPrecision" font-size="110">
    <text aria-hidden="true" x="{label_x}0" y="150" fill="#010101" fill-opacity=".3" transform="scale(.1)">{label}</text>
    <text x="{label_x}0" y="140" transform="scale(.1)">{label}</text>
    <text aria-hidden="true" x="{value_x}0" y="150" fill="#010101" fill-opacity=".3" transform="scale(.1)">{value}</text>
    <text x="{value_x}0" y="140" transform="scale(.1)">{value}</text>
  </g>
</svg>"##,
        total_width = total_width,
        label_width = label_width,
        value_width = value_width,
        color = color,
        label = label,
        value = value,
        label_x = (label_width / 2.0) as u32,
        value_x = (label_width + value_width / 2.0) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escape_strips_control_chars_and_xml_noncharacters() {
        let escaped = xml_escape("cov\u{FFFE}test\u{FFFF}\x00\x07<&>\"'");
        assert_eq!(escaped, "covtest&lt;&amp;&gt;&quot;&apos;");
        assert!(!escaped.contains('\u{FFFE}'));
        assert!(!escaped.contains('\u{FFFF}'));

        let svg = render_badge("cov\u{FFFE}age", "85.0%\u{FFFF}", "#4c1");
        assert!(!svg.contains('\u{FFFE}'));
        assert!(!svg.contains('\u{FFFF}'));
        assert!(svg.contains("<title>covage: 85.0%</title>"));
    }
}
