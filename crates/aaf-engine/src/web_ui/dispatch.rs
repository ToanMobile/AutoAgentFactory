//! HTTP route dispatch and request-body handlers for the Web UI server.

use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::routes::{Route, action_needs_task_id, normalize_action};
use super::server::{HttpRequest, ShutdownState};
use super::sse::serve_sse;
use super::{
    APPROVE_DISABLED_MSG, HTML_CSP, UiBackend, UiConfig, backend_error_status, with_meta_policy,
    write_backend_result, write_http_response, write_json_error, write_json_response,
};
use crate::executors::reaper::validate_run_id;
use crate::git::worktree::validate_task_id;

const MAX_REPORT_HOURS: u64 = 24 * 365;
const MAX_KNOWLEDGE_WINDOW_HOURS: u64 = 90 * 24;
const DEFAULT_STREAM_LINES: usize = 120;
const MAX_STREAM_LINES: usize = 500;
const INDEX_HTML: &str = include_str!("index.html");
const STUDIO_HTML: &str = include_str!("studio.html");

pub(super) fn send_err(stream: &mut TcpStream, code: u16, msg: &str) {
    let _ = write_json_error(stream, code, msg);
}

pub(super) fn handle_route(
    stream: &mut TcpStream,
    cfg: &UiConfig,
    backend: &dyn UiBackend,
    shutdown: &ShutdownState,
    sse_active: &Arc<AtomicUsize>,
    req: &HttpRequest,
    route: Route,
) {
    match route {
        Route::Index => write_html(stream, INDEX_HTML),
        Route::Studio => write_html(stream, STUDIO_HTML),
        Route::Static(asset) => super::pwa::serve_static(
            stream,
            asset,
            req.headers.get("if-none-match").map(String::as_str),
        ),
        Route::Report => {
            let since = req
                .query
                .get("since")
                .or_else(|| req.query.get("hours"))
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&h| h > 0)
                .map(|h| h.min(MAX_REPORT_HOURS));
            let repo = query_non_empty(req, "repo");
            write_backend_result(stream, backend.report_json_scoped(since, repo));
        }
        Route::Doctor => {
            let repo = query_non_empty(req, "repo");
            write_backend_result(stream, backend.doctor_json_scoped(repo));
        }
        Route::Health => {
            let _ = write_json_response(stream, 200, &json!({ "ok": true }));
        }
        Route::Meta => write_backend_result(stream, with_meta_policy(backend.meta_json(), cfg)),
        Route::Status => write_backend_result(stream, backend.status_json()),
        Route::Accounts => {
            let refresh = req
                .query
                .get("refresh")
                .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));
            write_backend_result(stream, backend.accounts_json(refresh));
        }
        Route::Board => {
            let st = query_non_empty(req, "state");
            write_backend_result(stream, backend.board_json(st));
        }
        Route::TaskDetail(id) => with_task_id(stream, &id, |id| backend.task_detail_json(id)),
        Route::TaskDiff(id) => with_task_id(stream, &id, |id| backend.task_diff_json(id)),
        Route::TaskPipeline(id) => with_task_id(stream, &id, |id| backend.task_pipeline_json(id)),
        Route::TaskProof(id) => with_task_id(stream, &id, |id| backend.task_proof_json(id)),
        Route::ProofImage(id, idx) => match validate_task_id(&id) {
            Ok(()) => match backend.task_proof_image(&id, idx) {
                Ok(png) => {
                    let _ = write_http_response(stream, 200, "image/png", "", &png);
                }
                Err(msg) => send_err(stream, backend_error_status(&msg), &msg),
            },
            Err(e) => send_err(stream, 400, &format!("invalid task id: {e}")),
        },
        Route::Handover(id) => with_task_id(stream, &id, |id| backend.handover_json(id)),
        Route::ApprovePreview(id) => {
            with_task_id(stream, &id, |id| backend.approve_preview_json(id))
        }
        Route::StreamTail(run_id) => match validate_run_id(&run_id) {
            Ok(()) => {
                let max = req
                    .query
                    .get("max_lines")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(DEFAULT_STREAM_LINES)
                    .clamp(1, MAX_STREAM_LINES);
                let res = backend
                    .stream_tail_lines(&run_id, max)
                    .map(|lines| json!({ "ok": true, "run_id": run_id, "lines": lines }));
                write_backend_result(stream, res);
            }
            Err(e) => send_err(stream, 400, &format!("invalid run id: {e}")),
        },
        Route::Events => serve_sse(
            stream,
            backend,
            shutdown,
            sse_active,
            req.query.get("run_id"),
        ),
        Route::CreateTask => {
            if let Some(val) = parse_json_body::<Value>(stream, &req.body) {
                write_backend_result(stream, backend.create_task_json(&val));
            }
        }
        Route::ApproveCommit if !cfg.effective_allow_approve() => {
            send_err(stream, 403, APPROVE_DISABLED_MSG);
        }
        Route::ApproveCommit => handle_approve_post(stream, backend, &req.body),
        Route::Action => handle_action_post(stream, backend, &req.body),
        Route::MemoriesList => {
            let repo = query_non_empty(req, "repo");
            let category = query_non_empty(req, "category");
            let status = query_non_empty(req, "status");
            write_backend_result(stream, backend.memories_json(repo, category, status));
        }
        Route::MemoriesCreate => {
            if let Some(val) = parse_json_body::<Value>(stream, &req.body) {
                write_backend_result(stream, backend.create_memory_json(&val));
            }
        }
        Route::MemoriesPrunePreview => {
            let repo = query_non_empty(req, "repo");
            let below = req
                .query
                .get("below")
                .and_then(|s| s.parse::<u8>().ok())
                .map(|b| b.min(100));
            let expired_only = req
                .query
                .get("expired")
                .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));
            write_backend_result(
                stream,
                backend.prune_memories_preview_json(repo, below, expired_only),
            );
        }
        Route::MemoriesPruneApply => {
            let val = if req.body.is_empty() {
                json!({})
            } else {
                let Some(v) = parse_json_body::<Value>(stream, &req.body) else {
                    return;
                };
                v
            };
            write_backend_result(stream, backend.prune_memories_apply_json(&val));
        }
        Route::MemoryUpdate(id) => {
            if let Some(val) = parse_json_body::<Value>(stream, &req.body) {
                write_backend_result(stream, backend.update_memory_json(id, &val));
            }
        }
        Route::MemoryDelete(id) => {
            let repo = query_non_empty(req, "repo");
            write_backend_result(stream, backend.delete_memory_json(id, repo));
        }
        Route::SkillsList => {
            let repo = query_non_empty(req, "repo");
            write_backend_result(stream, backend.skills_json(repo));
        }
        Route::SkillsMatch => {
            if let Some(val) = parse_json_body::<Value>(stream, &req.body) {
                write_backend_result(stream, backend.skills_match_json(&val));
            }
        }
        Route::KnowledgeSummary => {
            let repo = query_non_empty(req, "repo");
            let since_hours = req
                .query
                .get("since_hours")
                .or_else(|| req.query.get("since"))
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&h| h > 0)
                .map(|h| h.min(MAX_KNOWLEDGE_WINDOW_HOURS));
            write_backend_result(stream, backend.knowledge_summary_json(repo, since_hours));
        }
        Route::BadRequest(msg) => send_err(stream, 400, msg),
        Route::MethodNotAllowed => send_err(stream, 405, "method not allowed"),
        Route::NotFound => send_err(stream, 404, "not found"),
    }
}

fn query_non_empty<'a>(req: &'a HttpRequest, key: &str) -> Option<&'a str> {
    req.query
        .get(key)
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn write_html(stream: &mut TcpStream, html: &str) {
    let csp = format!("Content-Security-Policy: {HTML_CSP}\r\n");
    let _ = write_http_response(
        stream,
        200,
        "text/html; charset=utf-8",
        &csp,
        html.as_bytes(),
    );
}

fn with_task_id(stream: &mut TcpStream, id: &str, f: impl FnOnce(&str) -> Result<Value, String>) {
    match validate_task_id(id) {
        Ok(()) => write_backend_result(stream, f(id)),
        Err(e) => send_err(stream, 400, &format!("invalid task id: {e}")),
    }
}

fn parse_json_body<T: DeserializeOwned>(stream: &mut TcpStream, body: &[u8]) -> Option<T> {
    match serde_json::from_slice(body) {
        Ok(v) => Some(v),
        Err(e) => {
            send_err(stream, 400, &format!("invalid JSON body: {e}"));
            None
        }
    }
}

#[derive(Deserialize)]
struct ApproveBody {
    task_id: String,
    lock_fp: String,
    #[serde(default)]
    reviewer: String,
}

fn handle_approve_post(stream: &mut TcpStream, backend: &dyn UiBackend, body: &[u8]) {
    let Some(p) = parse_json_body::<ApproveBody>(stream, body) else {
        return;
    };
    if let Err(e) = validate_task_id(&p.task_id) {
        return send_err(stream, 400, &format!("invalid task id: {e}"));
    }
    let lock_fp = p.lock_fp.trim();
    if lock_fp.is_empty() {
        return send_err(stream, 400, "lock_fp is required");
    }
    let rev = match p.reviewer.trim() {
        "" => "web-ui",
        other => other,
    };
    write_backend_result(stream, backend.approve_commit(&p.task_id, lock_fp, rev));
}

#[derive(Deserialize)]
struct ActionBody {
    action: String,
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    comments: Vec<Value>,
}

fn handle_action_post(stream: &mut TcpStream, backend: &dyn UiBackend, body: &[u8]) {
    let Some(p) = parse_json_body::<ActionBody>(stream, body) else {
        return;
    };
    let Some(normalized) = normalize_action(&p.action) else {
        return send_err(stream, 400, "unsupported action");
    };
    if normalized == "stop_run" {
        if let Err(e) = validate_run_id(p.task_id.trim()) {
            return send_err(stream, 400, &format!("invalid run id: {e}"));
        }
    } else if action_needs_task_id(normalized)
        && let Err(e) = validate_task_id(&p.task_id)
    {
        return send_err(stream, 400, &format!("invalid task id: {e}"));
    }
    let res = if p.comments.is_empty() {
        backend.mutate_task(normalized, p.task_id.trim(), p.note.trim())
    } else {
        backend.mutate_task_with_comments(normalized, p.task_id.trim(), p.note.trim(), &p.comments)
    };
    write_backend_result(stream, res);
}
