//! Read-only Model Context Protocol (MCP) server over Streamable HTTP (`POST /mcp`).
//!
//! Exposes five surgical, strictly read-only coverage tools so AI coding agents
//! (Claude Code, Cursor, Codex, etc.) can inspect uncovered hotspots, exact
//! uncovered line ranges, project trends/ratchets, and PR diff coverage gaps
//! directly from SQLite with minimal token overhead.
//!
//! Also serves a plain-Markdown hotspot summary (`GET /api/v1/projects/{id}/hotspots.md`)
//! for lightweight scripts and non-MCP agents.

use crate::routes::api_auth;
use crate::routes::coverage::{SeriesParams, resolve_series_or_newest};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use omnivore_core::model::api_key::ApiKey;
use omnivore_core::model::coverage::FileCoverage;
use omnivore_core::model::pr_patch::compact_line_ranges;
use omnivore_core::storage::Database;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

#[derive(Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
}

#[derive(Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

/// `GET /mcp` — SSE server-initiated streams are not used by this stateless
/// read-only endpoint, so return `405 Method Not Allowed` per Streamable HTTP.
pub async fn mcp_get() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        "Use POST /mcp for JSON-RPC requests",
    )
        .into_response()
}

/// `POST /mcp` — Streamable HTTP JSON-RPC 2.0 endpoint for read-only coverage tools.
pub async fn mcp_post(
    State(db): State<Database>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> Response {
    let validated_key = match api_auth::authenticate_mcp(&db, &headers).await {
        Ok(key) => key,
        Err((status, msg)) => return (status, msg).into_response(),
    };

    if req.jsonrpc != "2.0" {
        let id = req.id.unwrap_or(Value::Null);
        return (
            StatusCode::BAD_REQUEST,
            Json(JsonRpcResponse::err(
                id,
                -32600,
                "Invalid Request: jsonrpc must be \"2.0\"",
            )),
        )
            .into_response();
    }

    // Notifications carry no `id` and expect 202 Accepted with no body.
    let Some(id) = req.id else {
        return StatusCode::ACCEPTED.into_response();
    };

    let response = match req.method.as_str() {
        "initialize" => JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {
                        "listChanged": false
                    }
                },
                "serverInfo": {
                    "name": "omnivore",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": "Read-only code coverage server. Use list_projects, get_project_summary, get_uncovered_hotspots, get_file_uncovered_lines, and get_pr_patch_gaps to inspect coverage regressions and pinpoint exact uncovered line ranges."
            }),
        ),
        "ping" => JsonRpcResponse::ok(id, json!({})),
        "tools/list" => JsonRpcResponse::ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tool_call(&db, validated_key.as_ref(), id, req.params).await,
        other => JsonRpcResponse::err(id, -32601, format!("Method not found: {other}")),
    };

    (StatusCode::OK, Json(response)).into_response()
}

fn tool_definitions() -> Value {
    let ro_annotations = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    });

    json!([
        {
            "name": "list_projects",
            "description": "List tracked projects with latest line/branch coverage rates, ratchet floors, and pass/warn/fail status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tag": {
                        "type": "string",
                        "description": "Optional tag filter (case-insensitive substring match)."
                    }
                },
                "additionalProperties": false
            },
            "annotations": ro_annotations
        },
        {
            "name": "get_project_summary",
            "description": "Get latest coverage summary, available (target, source) series, delta versus the previous snapshot, thresholds, and ratchet floors for a project.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project identifier." },
                    "target": { "type": "string", "description": "Optional execution target (e.g., JVM_UNIT, ANDROID_INSTRUMENTED)." },
                    "source": { "type": "string", "description": "Optional coverage tool source (e.g., kover, jacoco, llvm-cov, go, python, lcov, cobertura)." }
                },
                "required": ["project_id"],
                "additionalProperties": false
            },
            "annotations": ro_annotations
        },
        {
            "name": "get_uncovered_hotspots",
            "description": "Return the files with the most uncovered executable lines in a project's latest snapshot, ranked worst-first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project identifier." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Max files to return (default 15)." },
                    "target": { "type": "string", "description": "Optional target filter." },
                    "source": { "type": "string", "description": "Optional source filter." }
                },
                "required": ["project_id"],
                "additionalProperties": false
            },
            "annotations": ro_annotations
        },
        {
            "name": "get_file_uncovered_lines",
            "description": "Return exact uncovered line numbers and compact contiguous line ranges for a single file in a project.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project identifier." },
                    "path": { "type": "string", "description": "File path or path suffix (e.g., src/auth.rs or auth.rs)." },
                    "target": { "type": "string", "description": "Optional target filter." },
                    "source": { "type": "string", "description": "Optional source filter." }
                },
                "required": ["project_id", "path"],
                "additionalProperties": false
            },
            "annotations": ro_annotations
        },
        {
            "name": "get_pr_patch_gaps",
            "description": "Return persisted PR diff/patch coverage and exact uncovered added or modified lines for a pull request (or the most recently analyzed PR).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project identifier." },
                    "pr_number": { "type": "integer", "minimum": 1, "description": "Optional PR number. Defaults to the latest analyzed PR for this project." },
                    "target": { "type": "string", "description": "Optional target filter." },
                    "source": { "type": "string", "description": "Optional source filter." }
                },
                "required": ["project_id"],
                "additionalProperties": false
            },
            "annotations": ro_annotations
        }
    ])
}

#[derive(Deserialize)]
struct ToolCallParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

fn tool_ok(text: String, structured: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
        "isError": false
    })
}

fn tool_err(message: impl Into<String>) -> Value {
    let msg = message.into();
    json!({
        "content": [{ "type": "text", "text": msg }],
        "isError": true
    })
}

async fn handle_tool_call(
    db: &Database,
    key: Option<&ApiKey>,
    id: Value,
    params: Option<Value>,
) -> JsonRpcResponse {
    let Some(params_val) = params else {
        return JsonRpcResponse::err(id, -32602, "Missing params for tools/call");
    };
    let call: ToolCallParams = match serde_json::from_value(params_val) {
        Ok(c) => c,
        Err(e) => {
            return JsonRpcResponse::err(id, -32602, format!("Invalid tool call params: {e}"));
        }
    };

    let args = if call.arguments.is_null() {
        json!({})
    } else {
        call.arguments
    };

    let result = match call.name.as_str() {
        "list_projects" => tool_list_projects(db, key, &args).await,
        "get_project_summary" => tool_get_project_summary(db, key, &args).await,
        "get_uncovered_hotspots" => tool_get_uncovered_hotspots(db, key, &args).await,
        "get_file_uncovered_lines" => tool_get_file_uncovered_lines(db, key, &args).await,
        "get_pr_patch_gaps" => tool_get_pr_patch_gaps(db, key, &args).await,
        other => {
            return JsonRpcResponse::err(id, -32602, format!("Unknown tool: {other}"));
        }
    };

    JsonRpcResponse::ok(id, result)
}

async fn tool_list_projects(db: &Database, key: Option<&ApiKey>, args: &Value) -> Value {
    let tag_filter = args
        .get("tag")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let global = db.get_global_settings().await.unwrap_or_default();
    let projects = match db.list_projects().await {
        Ok(p) => p,
        Err(e) => return tool_err(format!("Failed to list projects: {e}")),
    };

    let scoped_id = key.and_then(|k| k.project_id.as_deref());
    let mut items = Vec::new();
    let mut lines = Vec::new();

    for project in projects {
        if let Some(allowed) = scoped_id
            && project.id != allowed
        {
            continue;
        }
        if let Some(ref want_tag) = tag_filter {
            let matches_tag = project
                .tags
                .as_deref()
                .map(|t| {
                    t.split(',')
                        .any(|part| part.trim().eq_ignore_ascii_case(want_tag))
                })
                .unwrap_or(false);
            if !matches_tag {
                continue;
            }
        }

        let latest = db
            .get_latest_snapshot_summary(&project.id)
            .await
            .ok()
            .flatten();
        let line_good = project
            .line_threshold
            .unwrap_or(global.default_line_threshold);
        let line_warn = project
            .line_warn_threshold
            .unwrap_or(global.default_line_warn_threshold);

        let status = match latest.as_ref() {
            Some(s) if s.line_rate >= line_good => "passing",
            Some(s) if s.line_rate >= line_warn => "warning",
            Some(_) => "failing",
            None => "no_data",
        };

        if let Some(ref s) = latest {
            lines.push(format!(
                "- {} (`{}`): Line {:.1}% ({}/{}), Branch {:.1}% [{}]",
                project.name,
                project.id,
                s.line_rate * 100.0,
                s.lines_covered,
                s.lines_total,
                s.branch_rate * 100.0,
                status
            ));
        } else {
            lines.push(format!(
                "- {} (`{}`): no snapshots yet",
                project.name, project.id
            ));
        }

        items.push(json!({
            "id": project.id,
            "name": project.name,
            "github_repo": project.github_repo,
            "tags": project.tags,
            "status": status,
            "ratchet_enabled": project.ratchet_enabled,
            "ratchet_line_floor": project.ratchet_line_floor,
            "patch_threshold": project.patch_threshold,
            "latest": latest.map(|s| json!({
                "target": s.target,
                "source": s.source,
                "branch": s.branch,
                "commit_sha": s.commit_sha,
                "line_rate": s.line_rate,
                "branch_rate": s.branch_rate,
                "lines_covered": s.lines_covered,
                "lines_total": s.lines_total,
                "created_at": s.created_at.to_rfc3339()
            }))
        }));
    }

    let text = if lines.is_empty() {
        "No matching projects found.".to_string()
    } else {
        format!("Tracked projects ({}):\n{}", items.len(), lines.join("\n"))
    };

    tool_ok(text, json!({ "projects": items }))
}

async fn tool_get_project_summary(db: &Database, key: Option<&ApiKey>, args: &Value) -> Value {
    let Some(project_id) = args.get("project_id").and_then(Value::as_str) else {
        return tool_err("Missing required argument: project_id");
    };
    if let Err((_, msg)) = api_auth::enforce_project_scope(key, project_id) {
        return tool_err(msg);
    }

    let project = match db.get_project(project_id).await {
        Ok(Some(p)) => p,
        Ok(None) => return tool_err(format!("Project '{project_id}' not found")),
        Err(e) => return tool_err(format!("Failed to load project: {e}")),
    };

    let series_params = SeriesParams {
        target: args.get("target").and_then(Value::as_str).map(String::from),
        source: args.get("source").and_then(Value::as_str).map(String::from),
    };

    let available_series = db
        .get_series_for_project(project_id)
        .await
        .unwrap_or_default();
    let Some((target, source)) = resolve_series_or_newest(db, project_id, &series_params).await
    else {
        return tool_err(format!(
            "No matching coverage snapshots found for project '{project_id}'"
        ));
    };

    let recent = db
        .get_snapshot_summaries_by_series(project_id, &target, &source, 2)
        .await
        .unwrap_or_default();
    let Some(latest) = recent.first() else {
        return tool_err(format!("No snapshots found for series {target}/{source}"));
    };
    let previous = recent.get(1);
    let line_delta = previous.map(|p| latest.line_rate - p.line_rate);
    let branch_delta = previous.map(|p| latest.branch_rate - p.branch_rate);

    let global = db.get_global_settings().await.unwrap_or_default();
    let line_good = project
        .line_threshold
        .unwrap_or(global.default_line_threshold);
    let line_warn = project
        .line_warn_threshold
        .unwrap_or(global.default_line_warn_threshold);

    let ratchets = db
        .list_series_ratchets(project_id)
        .await
        .unwrap_or_default();
    let series_ratchet = ratchets
        .iter()
        .find(|r| r.target == target && r.source == source);

    let mut text = format!(
        "Project: {} (`{}`)\nSeries: {} / {}\nLine: {:.1}% ({}/{})\nBranch: {:.1}% ({}/{})\nFiles: {}",
        project.name,
        project.id,
        target,
        source,
        latest.line_rate * 100.0,
        latest.lines_covered,
        latest.lines_total,
        latest.branch_rate * 100.0,
        latest.branches_covered,
        latest.branches_total,
        latest.file_count
    );
    if let Some(d) = line_delta {
        text.push_str(&format!("\nLine delta vs previous: {:+.2}%", d * 100.0));
    }
    if let Some(sr) = series_ratchet
        && let Some(floor) = sr.line_floor
    {
        text.push_str(&format!("\nRatchet line floor: {:.1}%", floor * 100.0));
    }

    let structured = json!({
        "project": {
            "id": project.id,
            "name": project.name,
            "github_repo": project.github_repo,
            "source_root": project.source_root,
            "ratchet_enabled": project.ratchet_enabled,
            "patch_threshold": project.patch_threshold,
            "line_threshold": line_good,
            "line_warn_threshold": line_warn,
        },
        "series": { "target": target, "source": source },
        "available_series": available_series
            .into_iter()
            .map(|(t, s)| json!({ "target": t, "source": s }))
            .collect::<Vec<_>>(),
        "latest": {
            "id": latest.id,
            "branch": latest.branch,
            "commit_sha": latest.commit_sha,
            "line_rate": latest.line_rate,
            "branch_rate": latest.branch_rate,
            "lines_covered": latest.lines_covered,
            "lines_total": latest.lines_total,
            "branches_covered": latest.branches_covered,
            "branches_total": latest.branches_total,
            "file_count": latest.file_count,
            "created_at": latest.created_at.to_rfc3339(),
        },
        "delta": {
            "line_rate": line_delta,
            "branch_rate": branch_delta,
        },
        "ratchet": series_ratchet.map(|sr| json!({
            "line_floor": sr.line_floor,
            "branch_floor": sr.branch_floor,
        }))
    });

    tool_ok(text, structured)
}

async fn load_latest_files(
    db: &Database,
    project_id: &str,
    target: Option<&str>,
    source: Option<&str>,
) -> Result<(String, String, Vec<FileCoverage>), String> {
    let params = SeriesParams {
        target: target.map(String::from),
        source: source.map(String::from),
    };
    let (resolved_target, resolved_source) = resolve_series_or_newest(db, project_id, &params)
        .await
        .ok_or_else(|| format!("No coverage snapshots found for project '{project_id}'"))?;

    let snapshot = db
        .get_latest_snapshot_by_series(project_id, &resolved_target, &resolved_source)
        .await
        .map_err(|e| format!("Database error: {e}"))?
        .ok_or_else(|| format!("No snapshot found for {resolved_target}/{resolved_source}"))?;

    let Some(files_json) = snapshot.files_json else {
        return Err(
            "Latest snapshot is summary-only (file-level coverage was pruned by retention)"
                .to_string(),
        );
    };

    let files: Vec<FileCoverage> = serde_json::from_str(&files_json)
        .map_err(|e| format!("Failed to parse stored file coverage: {e}"))?;

    Ok((resolved_target, resolved_source, files))
}

async fn tool_get_uncovered_hotspots(db: &Database, key: Option<&ApiKey>, args: &Value) -> Value {
    let Some(project_id) = args.get("project_id").and_then(Value::as_str) else {
        return tool_err("Missing required argument: project_id");
    };
    if let Err((_, msg)) = api_auth::enforce_project_scope(key, project_id) {
        return tool_err(msg);
    }

    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(15)
        .clamp(1, 100) as usize;
    let target = args.get("target").and_then(Value::as_str);
    let source = args.get("source").and_then(Value::as_str);

    let (resolved_target, resolved_source, files) =
        match load_latest_files(db, project_id, target, source).await {
            Ok(data) => data,
            Err(msg) => return tool_err(msg),
        };

    let hotspots = compute_hotspots(&files, limit);

    let mut lines = Vec::new();
    for h in &hotspots {
        let preview = if h.uncovered_ranges.len() > 8 {
            format!(
                "{}, ... (+{} ranges)",
                h.uncovered_ranges[..8].join(", "),
                h.uncovered_ranges.len() - 8
            )
        } else {
            h.uncovered_ranges.join(", ")
        };
        lines.push(format!(
            "- `{}` — {:.1}% ({}/{} covered, {} uncovered; lines: {})",
            h.path,
            h.line_rate * 100.0,
            h.lines_covered,
            h.lines_total,
            h.lines_uncovered,
            preview
        ));
    }

    let text = if lines.is_empty() {
        format!(
            "No uncovered hotspots in `{project_id}` ({resolved_target}/{resolved_source}) — 100% covered."
        )
    } else {
        format!(
            "Top {} uncovered hotspots for `{project_id}` ({resolved_target}/{resolved_source}):\n{}",
            lines.len(),
            lines.join("\n")
        )
    };

    tool_ok(
        text,
        json!({
            "project_id": project_id,
            "target": resolved_target,
            "source": resolved_source,
            "hotspots": hotspots,
        }),
    )
}

#[derive(Serialize)]
struct HotspotEntry {
    path: String,
    line_rate: f64,
    lines_covered: usize,
    lines_total: usize,
    lines_uncovered: usize,
    uncovered_ranges: Vec<String>,
}

fn compute_hotspots(files: &[FileCoverage], limit: usize) -> Vec<HotspotEntry> {
    let mut entries: Vec<HotspotEntry> = files
        .iter()
        .filter_map(|f| {
            let total = f.lines.len();
            if total == 0 {
                return None;
            }
            let uncovered: Vec<i32> = f
                .lines
                .iter()
                .filter(|l| l.hit_count == 0)
                .map(|l| l.line_number)
                .collect();
            if uncovered.is_empty() {
                return None;
            }
            let covered = total - uncovered.len();
            Some(HotspotEntry {
                path: f.path.clone(),
                line_rate: f.line_rate,
                lines_covered: covered,
                lines_total: total,
                lines_uncovered: uncovered.len(),
                uncovered_ranges: compact_line_ranges(&uncovered),
            })
        })
        .collect();

    entries.sort_by(|a, b| {
        b.lines_uncovered
            .cmp(&a.lines_uncovered)
            .then_with(|| a.path.cmp(&b.path))
    });
    entries.truncate(limit);
    entries
}

fn normalize_path(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

fn find_file<'a>(files: &'a [FileCoverage], query: &str) -> Option<&'a FileCoverage> {
    let want = normalize_path(query);
    if want.is_empty() {
        return None;
    }

    if let Some(exact) = files.iter().find(|f| normalize_path(&f.path) == want) {
        return Some(exact);
    }

    let suffix = format!("/{want}");
    files
        .iter()
        .filter(|f| {
            let p = normalize_path(&f.path);
            p.ends_with(&suffix) || want.ends_with(&format!("/{p}"))
        })
        .max_by_key(|f| f.path.len())
}

async fn tool_get_file_uncovered_lines(db: &Database, key: Option<&ApiKey>, args: &Value) -> Value {
    let Some(project_id) = args.get("project_id").and_then(Value::as_str) else {
        return tool_err("Missing required argument: project_id");
    };
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return tool_err("Missing required argument: path");
    };
    if let Err((_, msg)) = api_auth::enforce_project_scope(key, project_id) {
        return tool_err(msg);
    }

    let target = args.get("target").and_then(Value::as_str);
    let source = args.get("source").and_then(Value::as_str);

    let (resolved_target, resolved_source, files) =
        match load_latest_files(db, project_id, target, source).await {
            Ok(data) => data,
            Err(msg) => return tool_err(msg),
        };

    let Some(file) = find_file(&files, path) else {
        return tool_err(format!(
            "File '{path}' not found in `{project_id}` ({resolved_target}/{resolved_source})"
        ));
    };

    let mut uncovered_lines: Vec<i32> = file
        .lines
        .iter()
        .filter(|l| l.hit_count == 0)
        .map(|l| l.line_number)
        .collect();
    uncovered_lines.sort_unstable();
    uncovered_lines.dedup();

    let total = file.lines.len();
    let covered = total.saturating_sub(uncovered_lines.len());
    let ranges = compact_line_ranges(&uncovered_lines);

    let text = if uncovered_lines.is_empty() {
        format!(
            "`{}` ({resolved_target}/{resolved_source}): 100.0% covered ({covered}/{total} lines).",
            file.path
        )
    } else {
        format!(
            "`{}` ({resolved_target}/{resolved_source}): {:.1}% ({covered}/{total} covered, {} uncovered)\nUncovered line ranges: {}",
            file.path,
            file.line_rate * 100.0,
            uncovered_lines.len(),
            ranges.join(", ")
        )
    };

    tool_ok(
        text,
        json!({
            "project_id": project_id,
            "target": resolved_target,
            "source": resolved_source,
            "path": file.path,
            "line_rate": file.line_rate,
            "branch_rate": file.branch_rate,
            "lines_covered": covered,
            "lines_total": total,
            "uncovered_lines": uncovered_lines,
            "uncovered_ranges": ranges,
        }),
    )
}

async fn tool_get_pr_patch_gaps(db: &Database, key: Option<&ApiKey>, args: &Value) -> Value {
    let Some(project_id) = args.get("project_id").and_then(Value::as_str) else {
        return tool_err("Missing required argument: project_id");
    };
    if let Err((_, msg)) = api_auth::enforce_project_scope(key, project_id) {
        return tool_err(msg);
    }

    let pr_number = args.get("pr_number").and_then(Value::as_i64);
    let target = args.get("target").and_then(Value::as_str);
    let source = args.get("source").and_then(Value::as_str);

    let records = match db
        .get_pr_patch_coverage(project_id, pr_number, target, source, 10)
        .await
    {
        Ok(r) => r,
        Err(e) => return tool_err(format!("Failed to load PR patch coverage: {e}")),
    };

    if records.is_empty() {
        let qualifier = pr_number
            .map(|n| format!(" for PR #{n}"))
            .unwrap_or_default();
        return tool_err(format!(
            "No PR patch coverage recorded for `{project_id}`{qualifier}. Upload coverage with `github_repo` and `pr_number` to populate PR diff coverage."
        ));
    }

    let mut sections = Vec::new();
    let mut json_records = Vec::new();

    for rec in records {
        let mut file_lines = Vec::new();
        let mut file_items = Vec::new();
        for f in &rec.uncovered_files {
            let ranges = compact_line_ranges(&f.uncovered_lines);
            file_lines.push(format!(
                "  - `{}` ({}/{} changed lines covered; uncovered: {})",
                f.path,
                f.lines_covered,
                f.lines_total,
                ranges.join(", ")
            ));
            file_items.push(json!({
                "path": f.path,
                "lines_covered": f.lines_covered,
                "lines_total": f.lines_total,
                "uncovered_lines": f.uncovered_lines,
                "uncovered_ranges": ranges,
            }));
        }

        let header = format!(
            "PR #{} ({}/{}) — Patch coverage {:.1}% ({}/{} changed lines covered)",
            rec.pr_number,
            rec.target,
            rec.source,
            rec.line_rate * 100.0,
            rec.lines_covered,
            rec.lines_total
        );
        if file_lines.is_empty() {
            sections.push(format!(
                "{header}\n  All changed executable lines are covered."
            ));
        } else {
            sections.push(format!("{header}\n{}", file_lines.join("\n")));
        }

        json_records.push(json!({
            "project_id": rec.project_id,
            "pr_number": rec.pr_number,
            "target": rec.target,
            "source": rec.source,
            "commit_sha": rec.commit_sha,
            "branch": rec.branch,
            "line_rate": rec.line_rate,
            "lines_covered": rec.lines_covered,
            "lines_total": rec.lines_total,
            "updated_at": rec.updated_at.to_rfc3339(),
            "uncovered_files": file_items,
        }));
    }

    tool_ok(
        sections.join("\n\n"),
        json!({
            "project_id": project_id,
            "pull_requests": json_records,
        }),
    )
}

#[derive(Deserialize)]
pub struct HotspotsQuery {
    pub limit: Option<usize>,
    pub target: Option<String>,
    pub source: Option<String>,
}

/// `GET /api/v1/projects/{project_id}/hotspots.md` — Markdown hotspot summary
/// for scripts and non-MCP agents.
pub async fn hotspots_markdown(
    State(db): State<Database>,
    Path(project_id): Path<String>,
    Query(query): Query<HotspotsQuery>,
) -> Result<([(header::HeaderName, &'static str); 1], String), (StatusCode, String)> {
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let (target, source, files) = load_latest_files(
        &db,
        &project_id,
        query.target.as_deref(),
        query.source.as_deref(),
    )
    .await
    .map_err(|msg| (StatusCode::NOT_FOUND, msg))?;

    let hotspots = compute_hotspots(&files, limit);
    let mut out = format!("# Uncovered Hotspots — `{project_id}` ({target}/{source})\n\n");
    if hotspots.is_empty() {
        out.push_str("All executable lines are covered.\n");
    } else {
        out.push_str("| File | Line Coverage | Uncovered Lines | Ranges |\n");
        out.push_str("|---|---:|---:|---|\n");
        for h in hotspots {
            let ranges = if h.uncovered_ranges.len() > 8 {
                format!("{}, ...", h.uncovered_ranges[..8].join(", "))
            } else {
                h.uncovered_ranges.join(", ")
            };
            out.push_str(&format!(
                "| `{}` | {:.1}% ({}/{}) | {} | {} |\n",
                h.path,
                h.line_rate * 100.0,
                h.lines_covered,
                h.lines_total,
                h.lines_uncovered,
                ranges
            ));
        }
    }

    Ok((
        [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
        out,
    ))
}
