//! Read-only Model Context Protocol (MCP) server over Streamable HTTP (`POST /mcp`).
//!
//! Exposes five surgical, strictly read-only coverage tools so AI coding agents
//! (Claude Code, Cursor, Codex, etc.) can inspect uncovered hotspots, exact
//! uncovered line ranges, project trends/ratchets, and PR diff coverage gaps
//! directly from SQLite with minimal token overhead.
//!
//! Also serves a plain-Markdown hotspot summary (`GET /api/v1/projects/{id}/hotspots.md`)
//! for lightweight scripts and non-MCP agents.

use crate::routes::coverage::{SeriesParams, resolve_series_or_newest};
use crate::routes::{api_auth, auth, rate_limit};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{Extensions, HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum_extra::extract::cookie::CookieJar;
use omnivore_core::model::api_key::ApiKey;
use omnivore_core::model::coverage::{FileCoverage, LineCoverage, target as coverage_target};
use omnivore_core::model::pr_patch::compact_line_ranges;
use omnivore_core::storage::Database;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_BATCH_SIZE: usize = 20;
const MAX_MCP_BODY_BYTES: usize = 64 * 1024;
const MAX_UNCOVERED_LINES_RETURNED: usize = 500;
const MAX_UNCOVERED_RANGES_RETURNED: usize = 100;
const MAX_MCP_PATH_BYTES: usize = 1024;
const MAX_LIST_PROJECTS_LIMIT: usize = 500;

type BatchFilesKey = (String, Option<String>, Option<String>);
type CachedSeriesFiles = Arc<(String, String, Vec<FileCoverage>)>;
type BatchFilesCache = HashMap<BatchFilesKey, CachedSeriesFiles>;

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

/// Validate `Origin` header per MCP Streamable HTTP DNS-rebinding guidance.
///
/// Requests with no `Origin` header (CLI / server-to-server MCP clients) are
/// allowed. Browser requests carrying `Origin` must use `http`/`https` and match
/// `OMNIVORE_CORS_ORIGINS`, `OMNIVORE_DASHBOARD_URL`, or explicit loopback on
/// both `Origin` and `Host` (or HTTP/2 `:authority`).
fn validate_mcp_origin(headers: &HeaderMap, uri: &Uri) -> Result<(), (StatusCode, String)> {
    let Some(origin_raw) = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };

    let Ok(origin_url) = reqwest::Url::parse(origin_raw) else {
        return Err((StatusCode::FORBIDDEN, "Malformed Origin header".to_string()));
    };
    if !matches!(origin_url.scheme(), "http" | "https") {
        return Err((
            StatusCode::FORBIDDEN,
            "Origin header must use http or https scheme".to_string(),
        ));
    }

    // Match against configured OMNIVORE_CORS_ORIGINS
    let cors = std::env::var("OMNIVORE_CORS_ORIGINS").unwrap_or_default();
    let cors = cors.trim();
    if cors == "*"
        || cors
            .split(',')
            .map(str::trim)
            .any(|allowed| !allowed.is_empty() && allowed.eq_ignore_ascii_case(origin_raw))
    {
        return Ok(());
    }

    // Match against configured OMNIVORE_DASHBOARD_URL origin
    if let Some(dash) = omnivore_core::webhooks::public_dashboard_url()
        && let Ok(dash_url) = reqwest::Url::parse(&dash)
        && dash_url.origin() == origin_url.origin()
    {
        return Ok(());
    }

    // Allow explicit local development origins ONLY when both Origin and Host
    // (or HTTP/2 `:authority`) are loopback (blocking DNS rebinding where
    // attacker.example resolves to 127.0.0.1 and sends Host: attacker.example).
    let is_loopback_host = |h: &str| {
        let lower = h.trim().trim_end_matches('.').to_ascii_lowercase();
        if lower == "localhost" {
            return true;
        }
        let bare = lower.trim_start_matches('[').trim_end_matches(']');
        bare.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    };
    if origin_url.host_str().is_some_and(is_loopback_host) {
        // Resolve effective host from `Host` header (HTTP/1.1) or `:authority`
        // (HTTP/2). Fail closed when neither is present or `Host` is malformed.
        let effective_host = match headers.get(header::HOST) {
            Some(raw_host) => raw_host.to_str().ok(),
            None => uri.authority().map(|a| a.as_str()),
        };
        let host_ok = effective_host
            .and_then(|host_hdr| {
                // Parse via synthetic URL so IPv6 brackets and optional ports are handled safely,
                // while rejecting userinfo/paths/queries/fragments smuggled in Host.
                reqwest::Url::parse(&format!("http://{host_hdr}")).ok()
            })
            .filter(|u| {
                u.username().is_empty()
                    && u.password().is_none()
                    && u.path() == "/"
                    && u.query().is_none()
                    && u.fragment().is_none()
            })
            .and_then(|u| u.host_str().map(str::to_string))
            .is_some_and(|h| is_loopback_host(&h));
        if host_ok {
            return Ok(());
        }
    }

    Err((
        StatusCode::FORBIDDEN,
        "Cross-origin MCP request rejected (Origin not allowed by OMNIVORE_DASHBOARD_URL, OMNIVORE_CORS_ORIGINS, or loopback policy)"
            .to_string(),
    ))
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
///
/// Validates `Origin`, authenticates, and rate-limits before parsing the JSON
/// payload, returning spec-compliant JSON-RPC 2.0 error objects (`-32700` /
/// `-32600` / `-32601` / `-32602`) and supporting single or bounded batch requests.
pub async fn mcp_post(
    State(db): State<Database>,
    uri: Uri,
    extensions: Extensions,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    if let Err((status, msg)) = validate_mcp_origin(&headers, &uri) {
        return (status, msg).into_response();
    }

    let peer_ip = extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|axum::extract::ConnectInfo(addr)| addr.ip());
    let rl_key = rate_limit::client_key(&headers, peer_ip);
    if let Err(err) = rate_limit::check_bucket(rate_limit::RateLimitBucket::Mcp, &rl_key, 1) {
        return err.into_response();
    }

    let policy = extensions
        .get::<auth::AuthPolicy>()
        .cloned()
        .unwrap_or_else(auth::AuthPolicy::from_env);
    let validated_key = match api_auth::authenticate_mcp_with_policy(&db, &policy, &headers).await {
        Ok(key) => key,
        Err((status, msg)) => return (status, msg).into_response(),
    };

    let body = match axum::body::to_bytes(body, MAX_MCP_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => {
            if err.to_string().contains("length limit exceeded") {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Json(JsonRpcResponse::err(
                        Value::Null,
                        -32600,
                        "MCP request payload too large",
                    )),
                )
                    .into_response();
            }
            return (
                StatusCode::BAD_REQUEST,
                Json(JsonRpcResponse::err(
                    Value::Null,
                    -32700,
                    "Failed to read request body",
                )),
            )
                .into_response();
        }
    };

    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(JsonRpcResponse::err(Value::Null, -32700, "Parse error")),
            )
                .into_response();
        }
    };

    let mut batch_cache: BatchFilesCache = HashMap::new();

    match parsed {
        Value::Object(obj) => {
            match process_single_rpc(&db, validated_key.as_ref(), &mut batch_cache, obj).await {
                Some(resp) => (StatusCode::OK, Json(resp)).into_response(),
                None => StatusCode::ACCEPTED.into_response(),
            }
        }
        Value::Array(items) => {
            if items.is_empty() || items.len() > MAX_BATCH_SIZE {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(JsonRpcResponse::err(
                        Value::Null,
                        -32600,
                        format!("Invalid batch: expected 1..={MAX_BATCH_SIZE} requests"),
                    )),
                )
                    .into_response();
            }
            // Account for the remaining items in the batch against the client's
            // rate-limit quota so a 20-item batch cannot amplify work 20x.
            let extra_cost = items.len().saturating_sub(1) as u32;
            if extra_cost > 0
                && let Err(err) =
                    rate_limit::check_bucket(rate_limit::RateLimitBucket::Mcp, &rl_key, extra_cost)
            {
                return err.into_response();
            }
            let mut responses = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::Object(obj) => {
                        if let Some(resp) =
                            process_single_rpc(&db, validated_key.as_ref(), &mut batch_cache, obj)
                                .await
                        {
                            responses.push(resp);
                        }
                    }
                    _ => {
                        responses.push(JsonRpcResponse::err(Value::Null, -32600, "Invalid Request"))
                    }
                }
            }
            if responses.is_empty() {
                StatusCode::ACCEPTED.into_response()
            } else {
                (StatusCode::OK, Json(responses)).into_response()
            }
        }
        _ => (
            StatusCode::BAD_REQUEST,
            Json(JsonRpcResponse::err(Value::Null, -32600, "Invalid Request")),
        )
            .into_response(),
    }
}

async fn process_single_rpc(
    db: &Database,
    key: Option<&ApiKey>,
    batch_cache: &mut BatchFilesCache,
    mut obj: Map<String, Value>,
) -> Option<JsonRpcResponse> {
    let has_id = obj.contains_key("id");
    let raw_id = obj.remove("id");

    // Per MCP 2025-03-26: RequestId MUST be a string or number (never null/bool/array/object).
    let id = if has_id {
        match raw_id {
            Some(v @ Value::String(_)) | Some(v @ Value::Number(_)) => Some(v),
            _ => {
                return Some(JsonRpcResponse::err(
                    Value::Null,
                    -32600,
                    "Invalid Request: id must be a string or number",
                ));
            }
        }
    } else {
        None
    };

    let jsonrpc_ok = obj
        .get("jsonrpc")
        .and_then(Value::as_str)
        .is_some_and(|v| v == "2.0");
    let method = obj.get("method").and_then(Value::as_str).map(String::from);

    if !jsonrpc_ok || method.is_none() {
        return Some(JsonRpcResponse::err(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: jsonrpc must be \"2.0\" and method must be a string",
        ));
    }
    let method = method.unwrap();
    let params = obj.remove("params");

    // JSON-RPC notifications omit `id` and expect no response body.
    let id = id?;

    // Per JSON-RPC 2.0 §4.2: when `params` is present, it MUST be a structured
    // value (Object or Array; Null is tolerated as omitted by many clients).
    if let Some(ref p) = params
        && !matches!(p, Value::Object(_) | Value::Array(_) | Value::Null)
    {
        return Some(JsonRpcResponse::err(
            id,
            -32602,
            "Invalid params: params must be an object or array",
        ));
    }

    let response = match method.as_str() {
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
        "tools/call" => handle_tool_call(db, key, batch_cache, id, params).await,
        other => JsonRpcResponse::err(id, -32601, format!("Method not found: {other}")),
    };

    Some(response)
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
                        "description": "Optional tag filter (exact case-insensitive match)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 500,
                        "description": "Optional maximum number of projects to return."
                    }
                },
                "additionalProperties": false
            },
            "annotations": ro_annotations
        },
        {
            "name": "get_project_summary",
            "description": "Get latest coverage summary, available (target, source) series, delta versus the previous snapshot on the same branch, thresholds, and ratchet floors for a project.",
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
                    "path": { "type": "string", "description": "File path or unambiguous path suffix (e.g., src/auth.rs or auth.rs)." },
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
            "description": "Return persisted PR diff/patch coverage and exact uncovered added or modified lines for a pull request (or the single most recently analyzed PR).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project identifier." },
                    "pr_number": { "type": "integer", "minimum": 1, "description": "Optional PR number. Defaults to the single most recently analyzed PR for this project." },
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
    arguments: Option<Value>,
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
    batch_cache: &mut BatchFilesCache,
    id: Value,
    params: Option<Value>,
) -> JsonRpcResponse {
    let Some(params_val) = params else {
        return JsonRpcResponse::err(id, -32602, "Missing params for tools/call");
    };
    let call: ToolCallParams = match serde_json::from_value(params_val) {
        Ok(c) => c,
        Err(_) => return JsonRpcResponse::err(id, -32602, "Invalid tool call params"),
    };

    let args = match call.arguments {
        None | Some(Value::Null) => json!({}),
        Some(obj @ Value::Object(_)) => obj,
        Some(_) => {
            return JsonRpcResponse::err(id, -32602, "Tool arguments must be a JSON object");
        }
    };

    let result = match call.name.as_str() {
        "list_projects" => tool_list_projects(db, key, &args).await,
        "get_project_summary" => tool_get_project_summary(db, key, &args).await,
        "get_uncovered_hotspots" => tool_get_uncovered_hotspots(db, key, batch_cache, &args).await,
        "get_file_uncovered_lines" => {
            tool_get_file_uncovered_lines(db, key, batch_cache, &args).await
        }
        "get_pr_patch_gaps" => tool_get_pr_patch_gaps(db, key, &args).await,
        other => {
            return JsonRpcResponse::err(id, -32602, format!("Unknown tool: {other}"));
        }
    };

    JsonRpcResponse::ok(id, result)
}

async fn tool_list_projects(db: &Database, key: Option<&ApiKey>, args: &Value) -> Value {
    let tag_filter = match args.get("tag") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        Some(_) => return tool_err("tag must be a string"),
    };

    let limit = match args.get("limit") {
        None | Some(Value::Null) => MAX_LIST_PROJECTS_LIMIT,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_LIST_PROJECTS_LIMIT as u64).contains(&n) => n as usize,
            _ => {
                return tool_err(format!(
                    "limit must be an integer between 1 and {MAX_LIST_PROJECTS_LIMIT}"
                ));
            }
        },
    };

    let global = match db.get_global_settings().await {
        Ok(g) => g,
        Err(e) => {
            tracing::error!(error = %e, "MCP get_global_settings failed");
            return tool_err("Internal database error");
        }
    };

    let scoped_id = key.and_then(|k| k.project_id.as_deref());
    let (projects, latest_map) = if let Some(pid) = scoped_id {
        // Avoid scanning every project and snapshot in the database when the
        // caller's API key is scoped to a single project.
        let project = match db.get_project(pid).await {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(error = %e, project_id = %pid, "MCP scoped get_project failed");
                return tool_err("Internal database error");
            }
        };
        let mut map = HashMap::new();
        if let Some(ref p) = project {
            match db.get_snapshot_summaries_for_project(&p.id, 1).await {
                Ok(mut snaps) => {
                    if let Some(snap) = snaps.pop() {
                        map.insert(p.id.clone(), snap);
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, project_id = %pid, "MCP scoped latest summary failed");
                    return tool_err("Internal database error");
                }
            }
        }
        (project.into_iter().collect::<Vec<_>>(), map)
    } else {
        let projects = match db.list_projects().await {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(error = %e, "MCP list_projects failed");
                return tool_err("Internal database error");
            }
        };
        let latest_map = match db.get_latest_snapshot_summaries_by_project().await {
            Ok(m) => m,
            Err(e) => {
                tracing::error!(error = %e, "MCP latest summaries query failed");
                return tool_err("Internal database error");
            }
        };
        (projects, latest_map)
    };

    let mut items = Vec::new();
    let mut lines = Vec::new();

    for project in projects {
        if items.len() >= limit {
            break;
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

        let latest = latest_map.get(&project.id);
        let line_good = project
            .line_threshold
            .unwrap_or(global.default_line_threshold);
        let line_warn = project
            .line_warn_threshold
            .unwrap_or(global.default_line_warn_threshold);

        let status = match latest {
            Some(s) if s.line_rate >= line_good => "passing",
            Some(s) if s.line_rate >= line_warn => "warning",
            Some(_) => "failing",
            None => "no_data",
        };

        if let Some(s) = latest {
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
        Err(e) => {
            tracing::error!(error = %e, %project_id, "MCP get_project failed");
            return tool_err("Internal database error");
        }
    };

    let target_arg = match optional_string_arg(args, "target") {
        Ok(v) => v,
        Err(msg) => return tool_err(msg),
    };
    let source_arg = match optional_string_arg(args, "source") {
        Ok(v) => v,
        Err(msg) => return tool_err(msg),
    };
    let series_params = SeriesParams {
        target: target_arg,
        source: source_arg,
    };

    let available_series = match db.get_series_for_project(project_id).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, %project_id, "MCP get_series_for_project failed");
            return tool_err("Internal database error");
        }
    };
    let Some((target, source)) = resolve_series_or_newest(db, project_id, &series_params).await
    else {
        return tool_err(format!(
            "No matching coverage snapshots found for project '{project_id}'"
        ));
    };

    let recent = match db
        .get_snapshot_summaries_by_series(project_id, &target, &source, 2)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, %project_id, "MCP get_snapshot_summaries_by_series failed");
            return tool_err("Internal database error");
        }
    };
    let Some(latest) = recent.first() else {
        return tool_err(format!("No snapshots found for series {target}/{source}"));
    };

    // Compare against the previous snapshot on the same branch when branch is recorded,
    // so feature-branch uploads never distort main's delta. Fetch 3 and pick strictly
    // an older snapshot after `latest` so a concurrent newer upload is never selected.
    let same_branch_recent = match latest.branch.as_deref().filter(|b| !b.is_empty()) {
        Some(branch) => match db
            .get_snapshot_summaries_by_series_and_branch(project_id, &target, &source, branch, 3)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %e, %project_id, "MCP same-branch summaries failed");
                return tool_err("Internal database error");
            }
        },
        None => Vec::new(),
    };
    let previous = if latest.branch.as_deref().is_some_and(|b| !b.is_empty()) {
        same_branch_recent
            .iter()
            .skip_while(|s| s.id != latest.id)
            .nth(1)
            .or_else(|| {
                same_branch_recent
                    .iter()
                    .find(|s| s.id != latest.id && s.created_at <= latest.created_at)
            })
    } else {
        recent
            .iter()
            .find(|s| s.id != latest.id && s.created_at <= latest.created_at)
    };
    let line_delta = previous.map(|p| latest.line_rate - p.line_rate);
    let branch_delta = previous.map(|p| latest.branch_rate - p.branch_rate);

    let global = match db.get_global_settings().await {
        Ok(g) => g,
        Err(e) => {
            tracing::error!(error = %e, %project_id, "MCP get_global_settings failed");
            return tool_err("Internal database error");
        }
    };
    let line_good = project
        .line_threshold
        .unwrap_or(global.default_line_threshold);
    let line_warn = project
        .line_warn_threshold
        .unwrap_or(global.default_line_warn_threshold);

    let series_ratchet = match db.get_series_ratchet(project_id, &target, &source).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, %project_id, "MCP get_series_ratchet failed");
            return tool_err("Internal database error");
        }
    };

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
    if let Some(ref sr) = series_ratchet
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

fn optional_string_arg(args: &Value, field: &str) -> Result<Option<String>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(format!("{field} must be a string")),
    }
}

enum LoadFilesError {
    NotFound(String),
    Internal,
}

async fn load_latest_files_cached(
    db: &Database,
    cache: &mut BatchFilesCache,
    project_id: &str,
    target: Option<&str>,
    source: Option<&str>,
) -> Result<CachedSeriesFiles, LoadFilesError> {
    // Normalize target/source aliases before cache lookup and also resolve the
    // canonical (target, source) series so aliases and omitted filters in the
    // same batch share a single deserialized Vec<FileCoverage>.
    let norm_target = target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| coverage_target::normalize(s).unwrap_or_else(|| s.to_string()));
    let norm_source = source
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());

    let req_key = (
        project_id.to_string(),
        norm_target.clone(),
        norm_source.clone(),
    );
    if let Some(hit) = cache.get(&req_key) {
        return Ok(Arc::clone(hit));
    }

    let params = SeriesParams {
        target: norm_target,
        source: norm_source,
    };
    let (resolved_target, resolved_source) = resolve_series_or_newest(db, project_id, &params)
        .await
        .ok_or_else(|| {
            LoadFilesError::NotFound(format!(
                "No coverage snapshots found for project '{project_id}'"
            ))
        })?;

    let resolved_key = (
        project_id.to_string(),
        Some(resolved_target.clone()),
        Some(resolved_source.clone()),
    );
    if let Some(hit) = cache.get(&resolved_key) {
        let hit = Arc::clone(hit);
        cache.insert(req_key, Arc::clone(&hit));
        return Ok(hit);
    }

    let snapshot = db
        .get_latest_snapshot_by_series(project_id, &resolved_target, &resolved_source)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, %project_id, "Failed to fetch latest snapshot");
            LoadFilesError::Internal
        })?
        .ok_or_else(|| {
            LoadFilesError::NotFound(format!(
                "No snapshot found for {resolved_target}/{resolved_source}"
            ))
        })?;

    let Some(files_json) = snapshot.files_json else {
        return Err(LoadFilesError::NotFound(
            "Latest snapshot is summary-only (file-level coverage was pruned by retention)"
                .to_string(),
        ));
    };

    let files: Vec<FileCoverage> = serde_json::from_str(&files_json).map_err(|e| {
        tracing::error!(error = %e, %project_id, "Failed to deserialize files_json");
        LoadFilesError::Internal
    })?;

    const MAX_BATCH_FILES_CACHE_ENTRIES: usize = 8;
    let loaded = Arc::new((resolved_target, resolved_source, files));
    if cache.len() >= MAX_BATCH_FILES_CACHE_ENTRIES {
        cache.clear();
    }
    cache.insert(resolved_key, Arc::clone(&loaded));
    cache.insert(req_key, Arc::clone(&loaded));
    Ok(loaded)
}

/// Summarize unique `(total, covered, uncovered)` line counts for a file's lines.
///
/// Fast path: zero allocations when lines have strictly increasing `line_number`
/// (true for all freshly parsed reports). Fallback: merges duplicate `line_number`
/// entries in legacy DB snapshots so a line covered in one entry is never counted
/// as uncovered and `covered + uncovered == total` always holds.
fn summarize_file_lines(lines: &[LineCoverage]) -> (usize, usize, Vec<i32>) {
    let strictly_increasing = lines
        .windows(2)
        .all(|w| w[0].line_number < w[1].line_number);
    if strictly_increasing {
        let total = lines.len();
        let uncovered: Vec<i32> = lines
            .iter()
            .filter(|l| l.hit_count <= 0)
            .map(|l| l.line_number)
            .collect();
        let covered = total.saturating_sub(uncovered.len());
        return (total, covered, uncovered);
    }

    let mut merged: BTreeMap<i32, i64> = BTreeMap::new();
    for l in lines {
        let slot = merged.entry(l.line_number).or_insert(0);
        *slot = slot.saturating_add(l.hit_count.max(0));
    }
    let total = merged.len();
    let uncovered: Vec<i32> = merged
        .into_iter()
        .filter(|&(_, hits)| hits == 0)
        .map(|(ln, _)| ln)
        .collect();
    let covered = total.saturating_sub(uncovered.len());
    (total, covered, uncovered)
}

fn count_file_lines(lines: &[LineCoverage]) -> (usize, usize) {
    let strictly_increasing = lines
        .windows(2)
        .all(|w| w[0].line_number < w[1].line_number);
    if strictly_increasing {
        let total = lines.len();
        let uncovered = lines.iter().filter(|l| l.hit_count <= 0).count();
        return (total, uncovered);
    }
    let (total, covered, _) = summarize_file_lines(lines);
    (total, total.saturating_sub(covered))
}

async fn tool_get_uncovered_hotspots(
    db: &Database,
    key: Option<&ApiKey>,
    batch_cache: &mut BatchFilesCache,
    args: &Value,
) -> Value {
    let Some(project_id) = args.get("project_id").and_then(Value::as_str) else {
        return tool_err("Missing required argument: project_id");
    };
    if let Err((_, msg)) = api_auth::enforce_project_scope(key, project_id) {
        return tool_err(msg);
    }

    let limit = match args.get("limit") {
        None | Some(Value::Null) => 15usize,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=100).contains(&n) => n as usize,
            _ => return tool_err("limit must be an integer between 1 and 100"),
        },
    };
    let target = match optional_string_arg(args, "target") {
        Ok(v) => v,
        Err(msg) => return tool_err(msg),
    };
    let source = match optional_string_arg(args, "source") {
        Ok(v) => v,
        Err(msg) => return tool_err(msg),
    };

    let loaded = match load_latest_files_cached(
        db,
        batch_cache,
        project_id,
        target.as_deref(),
        source.as_deref(),
    )
    .await
    {
        Ok(data) => data,
        Err(LoadFilesError::NotFound(msg)) => return tool_err(msg),
        Err(LoadFilesError::Internal) => return tool_err("Internal database error"),
    };
    let (resolved_target, resolved_source, files) = loaded.as_ref();

    let hotspots = compute_hotspots(files, limit);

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
    if limit == 0 {
        return Vec::new();
    }

    // First pass: rank candidates by uncovered line count without allocating
    // uncovered line vectors or compacting ranges for files outside the top `limit`.
    let mut ranked: Vec<(usize, usize, usize)> = files
        .iter()
        .enumerate()
        .filter_map(|(idx, f)| {
            let (total, uncovered) = count_file_lines(&f.lines);
            if total == 0 || uncovered == 0 {
                return None;
            }
            Some((uncovered, total, idx))
        })
        .collect();

    let cmp = |a: &(usize, usize, usize), b: &(usize, usize, usize)| {
        b.0.cmp(&a.0)
            .then_with(|| files[a.2].path.cmp(&files[b.2].path))
    };

    if ranked.len() > limit {
        ranked.select_nth_unstable_by(limit - 1, cmp);
        ranked.truncate(limit);
    }
    ranked.sort_unstable_by(cmp);

    ranked
        .into_iter()
        .map(|(_, _, idx)| {
            let f = &files[idx];
            let (total, covered, uncovered) = summarize_file_lines(&f.lines);
            let uncovered_count = uncovered.len();
            let mut ranges = compact_line_ranges(&uncovered);
            ranges.truncate(MAX_UNCOVERED_RANGES_RETURNED);
            HotspotEntry {
                path: f.path.clone(),
                line_rate: f.line_rate,
                lines_covered: covered,
                lines_total: total,
                lines_uncovered: uncovered_count,
                uncovered_ranges: ranges,
            }
        })
        .collect()
}

fn normalize_path(path: &str) -> String {
    let replaced = path.trim().replace('\\', "/");
    let mut slice = replaced.as_str();
    loop {
        if let Some(rest) = slice.strip_prefix('/') {
            slice = rest;
        } else if let Some(rest) = slice.strip_prefix("./") {
            slice = rest;
        } else {
            break;
        }
    }
    slice.to_string()
}

enum FileMatch<'a> {
    Found(&'a FileCoverage),
    Ambiguous(Vec<String>),
    NotFound,
}

fn find_file<'a>(files: &'a [FileCoverage], query: &str) -> FileMatch<'a> {
    let want = normalize_path(query);
    if want.is_empty() {
        return FileMatch::NotFound;
    }

    let suffix = format!("/{want}");
    let mut suffix_matches: Vec<&FileCoverage> = Vec::new();
    for f in files {
        let norm = normalize_path(&f.path);
        if norm == want {
            return FileMatch::Found(f);
        }
        if norm.ends_with(&suffix) {
            suffix_matches.push(f);
        }
    }

    match suffix_matches.as_slice() {
        [] => FileMatch::NotFound,
        [only] => FileMatch::Found(only),
        many => {
            let mut paths: Vec<String> = many.iter().map(|f| f.path.clone()).collect();
            paths.sort();
            paths.truncate(10);
            FileMatch::Ambiguous(paths)
        }
    }
}

async fn tool_get_file_uncovered_lines(
    db: &Database,
    key: Option<&ApiKey>,
    batch_cache: &mut BatchFilesCache,
    args: &Value,
) -> Value {
    let Some(project_id) = args.get("project_id").and_then(Value::as_str) else {
        return tool_err("Missing required argument: project_id");
    };
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return tool_err("Missing required argument: path");
    };
    if path.len() > MAX_MCP_PATH_BYTES {
        return tool_err(format!(
            "path is too long (maximum {MAX_MCP_PATH_BYTES} bytes)"
        ));
    }
    if let Err((_, msg)) = api_auth::enforce_project_scope(key, project_id) {
        return tool_err(msg);
    }

    let target = match optional_string_arg(args, "target") {
        Ok(v) => v,
        Err(msg) => return tool_err(msg),
    };
    let source = match optional_string_arg(args, "source") {
        Ok(v) => v,
        Err(msg) => return tool_err(msg),
    };

    let loaded = match load_latest_files_cached(
        db,
        batch_cache,
        project_id,
        target.as_deref(),
        source.as_deref(),
    )
    .await
    {
        Ok(data) => data,
        Err(LoadFilesError::NotFound(msg)) => return tool_err(msg),
        Err(LoadFilesError::Internal) => return tool_err("Internal database error"),
    };
    let (resolved_target, resolved_source, files) = loaded.as_ref();

    let file = match find_file(files, path) {
        FileMatch::Found(f) => f,
        FileMatch::NotFound => {
            return tool_err(format!(
                "File '{path}' not found in `{project_id}` ({resolved_target}/{resolved_source})"
            ));
        }
        FileMatch::Ambiguous(candidates) => {
            return tool_err(format!(
                "Path '{path}' matches multiple files in `{project_id}`; specify a more specific path: {}",
                candidates.join(", ")
            ));
        }
    };

    let (total, covered, mut uncovered_lines) = summarize_file_lines(&file.lines);
    let uncovered_count = uncovered_lines.len();
    let all_ranges = compact_line_ranges(&uncovered_lines);

    let truncated = uncovered_lines.len() > MAX_UNCOVERED_LINES_RETURNED
        || all_ranges.len() > MAX_UNCOVERED_RANGES_RETURNED;
    uncovered_lines.truncate(MAX_UNCOVERED_LINES_RETURNED);
    let ranges: Vec<String> = all_ranges
        .into_iter()
        .take(MAX_UNCOVERED_RANGES_RETURNED)
        .collect();

    let text = if uncovered_count == 0 {
        format!(
            "`{}` ({resolved_target}/{resolved_source}): 100.0% covered ({covered}/{total} lines).",
            file.path
        )
    } else {
        let suffix = if truncated { " (truncated)" } else { "" };
        format!(
            "`{}` ({resolved_target}/{resolved_source}): {:.1}% ({covered}/{total} covered, {uncovered_count} uncovered)\nUncovered line ranges{suffix}: {}",
            file.path,
            file.line_rate * 100.0,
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
            "lines_uncovered": uncovered_count,
            "uncovered_lines": uncovered_lines,
            "uncovered_ranges": ranges,
            "truncated": truncated,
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

    let pr_number = match args.get("pr_number") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_i64() {
            Some(n) if n >= 1 => Some(n),
            _ => return tool_err("pr_number must be an integer >= 1"),
        },
    };
    let target_raw = match optional_string_arg(args, "target") {
        Ok(v) => v,
        Err(msg) => return tool_err(msg),
    };
    let normalized_target = target_raw.map(|s| coverage_target::normalize(&s).unwrap_or(s));
    let source = match optional_string_arg(args, "source") {
        Ok(v) => v.map(|s| s.to_ascii_lowercase()),
        Err(msg) => return tool_err(msg),
    };

    let records = match db
        .get_pr_patch_coverage(
            project_id,
            pr_number,
            normalized_target.as_deref(),
            source.as_deref(),
            10,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, %project_id, "MCP get_pr_patch_gaps failed");
            return tool_err("Internal database error");
        }
    };

    if records.is_empty() {
        let qualifier = pr_number
            .map(|n| format!(" for PR #{n}"))
            .unwrap_or_default();
        return tool_err(format!(
            "No PR patch coverage recorded for `{project_id}`{qualifier}. Upload coverage with `github_repo` and `pr_number` to populate PR diff coverage."
        ));
    }

    const MAX_PR_UNCOVERED_FILES: usize = 50;

    let mut sections = Vec::new();
    let mut json_records = Vec::new();

    for rec in records {
        let total_uncovered_files = rec.uncovered_files.len();
        let files_truncated = total_uncovered_files > MAX_PR_UNCOVERED_FILES;
        let mut file_lines = Vec::new();
        let mut file_items = Vec::new();
        for f in rec.uncovered_files.iter().take(MAX_PR_UNCOVERED_FILES) {
            let all_ranges = compact_line_ranges(&f.uncovered_lines);
            let lines_truncated = f.uncovered_lines.len() > MAX_UNCOVERED_LINES_RETURNED;
            let ranges_truncated = all_ranges.len() > MAX_UNCOVERED_RANGES_RETURNED;
            let shown_lines: Vec<i32> = f
                .uncovered_lines
                .iter()
                .copied()
                .take(MAX_UNCOVERED_LINES_RETURNED)
                .collect();
            let shown_ranges: Vec<String> = all_ranges
                .into_iter()
                .take(MAX_UNCOVERED_RANGES_RETURNED)
                .collect();
            let suffix = if ranges_truncated || lines_truncated {
                " (truncated)"
            } else {
                ""
            };
            file_lines.push(format!(
                "  - `{}` ({}/{} changed lines covered; uncovered: {}{suffix})",
                f.path,
                f.lines_covered,
                f.lines_total,
                shown_ranges.join(", ")
            ));
            file_items.push(json!({
                "path": f.path,
                "lines_covered": f.lines_covered,
                "lines_total": f.lines_total,
                "uncovered_lines": shown_lines,
                "uncovered_ranges": shown_ranges,
                "truncated": lines_truncated || ranges_truncated,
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
            let mut block = format!("{header}\n{}", file_lines.join("\n"));
            if files_truncated {
                block.push_str(&format!(
                    "\n  … showing {MAX_PR_UNCOVERED_FILES} of {total_uncovered_files} files with uncovered lines."
                ));
            }
            sections.push(block);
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
            "uncovered_files_total": total_uncovered_files,
            "files_truncated": files_truncated,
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
///
/// Accepts either a valid API key (`Authorization: Bearer` / `X-API-Key`,
/// respecting project scope) or an authenticated browser session cookie. Fails
/// closed whenever `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` (even without OAuth)
/// or API keys are active.
pub async fn hotspots_markdown(
    State(db): State<Database>,
    extensions: Extensions,
    headers: HeaderMap,
    jar: CookieJar,
    Path(project_id): Path<String>,
    Query(query): Query<HotspotsQuery>,
) -> Response {
    let peer_ip = extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|axum::extract::ConnectInfo(addr)| addr.ip());
    if let Err(err) = rate_limit::check_bucket(
        rate_limit::RateLimitBucket::Hotspots,
        &rate_limit::client_key(&headers, peer_ip),
        1,
    ) {
        return err.into_response();
    }

    match hotspots_markdown_inner(db, extensions, headers, jar, project_id, query).await {
        Ok(ok) => ok.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn hotspots_markdown_inner(
    db: Database,
    extensions: Extensions,
    headers: HeaderMap,
    jar: CookieJar,
    project_id: String,
    query: HotspotsQuery,
) -> Result<([(header::HeaderName, &'static str); 1], String), (StatusCode, String)> {
    // Check API key first (machine clients), else fall back to session cookie if OAuth is on.
    let policy = extensions
        .get::<auth::AuthPolicy>()
        .cloned()
        .unwrap_or_else(auth::AuthPolicy::from_env);
    if api_auth::extract_api_key_strict(&headers)?.is_some() {
        let key = api_auth::authenticate_mcp_with_policy(&db, &policy, &headers).await?;
        api_auth::enforce_project_scope(key.as_ref(), &project_id)?;
    } else if policy.oauth_enabled()
        && let Some(user) = auth::extract_user(&db, &jar).await
    {
        // Logged-in browser user may read hotspots only if authorized for this instance.
        if !auth::is_authorized_viewer_with_policy(&db, &policy, &user).await {
            return Err((StatusCode::FORBIDDEN, "Forbidden".to_string()));
        }
    } else {
        // Enforce same fail-closed rule as `/mcp` (handles REQUIRE_LOGIN_TO_VIEW even without OAuth).
        let _ = api_auth::authenticate_mcp_with_policy(&db, &policy, &headers).await?;
    }

    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let mut cache = BatchFilesCache::new();
    let loaded = match load_latest_files_cached(
        &db,
        &mut cache,
        &project_id,
        query.target.as_deref(),
        query.source.as_deref(),
    )
    .await
    {
        Ok(data) => data,
        Err(LoadFilesError::NotFound(msg)) => return Err((StatusCode::NOT_FOUND, msg)),
        Err(LoadFilesError::Internal) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            ));
        }
    };
    let (target, source, files) = loaded.as_ref();

    let hotspots = compute_hotspots(files, limit);
    let safe_project = omnivore_core::validation::sanitize_markdown_cell(&project_id);
    let safe_target = omnivore_core::validation::sanitize_markdown_cell(target);
    let safe_source = omnivore_core::validation::sanitize_markdown_cell(source);
    let mut out =
        format!("# Uncovered Hotspots — `{safe_project}` (`{safe_target}` / `{safe_source}`)\n\n");
    if hotspots.is_empty() {
        out.push_str("All executable lines are covered.\n");
    } else {
        out.push_str("| File | Line Coverage | Uncovered Lines | Ranges |\n");
        out.push_str("|---|---:|---:|---|\n");
        for h in hotspots {
            let safe_path = omnivore_core::validation::sanitize_markdown_cell(&h.path);
            let ranges = if h.uncovered_ranges.len() > 8 {
                format!("{}, ...", h.uncovered_ranges[..8].join(", "))
            } else {
                h.uncovered_ranges.join(", ")
            };
            out.push_str(&format!(
                "| `{safe_path}` | {:.1}% ({}/{}) | {} | {} |\n",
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
