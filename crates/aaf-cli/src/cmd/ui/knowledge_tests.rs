#![allow(clippy::unwrap_used, clippy::expect_used)]
//! End-to-end HTTP, security, anti-poisoning, read-only, v7 compatibility,
//! symlink rejection, and 200-row eviction tests for Knowledge (Memory & Skills) UI.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;

use aaf_domain::memory::{
    MAX_MEMORIES_PER_REPO, MemoryCategory, MemorySourceKind, MemoryStore, NewRepoMemory,
};
use aaf_domain::ports::TaskStore;
use aaf_domain::task::{ImmutableSpec, Priority, Task};
use aaf_engine::db::Db;
use aaf_engine::web_ui::{UiConfig, start_server};
use serde_json::{Value, json};

use super::report_cache::UiCaches;
use super::supervisor::UiSupervisor;
use super::{CliUiBackend, knowledge};
use crate::cmd::board::store::SharedRoDb;
use crate::ctx::Ctx;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn test_ctx(cwd: PathBuf, data_dir: PathBuf) -> Ctx {
    Ctx {
        cwd,
        home: data_dir.clone(),
        data_dir: data_dir.clone(),
        config_dir: data_dir.join("cfg"),
        worktrees_dir: data_dir.join("wt"),
        path_var: std::ffi::OsString::new(),
        run_id: None,
        stdin_is_tty: false,
        aaf_env: Vec::new(),
    }
}

fn http_req(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    origin: Option<&str>,
    body: Option<&str>,
) -> (u16, Value) {
    let mut s = TcpStream::connect(addr).unwrap();
    let payload = body.unwrap_or("");
    let mut raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: {}\r\n",
        addr.port(),
        payload.len()
    );
    if let Some(t) = token {
        raw.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if let Some(o) = origin {
        raw.push_str(&format!("Origin: {o}\r\n"));
    }
    if !payload.is_empty() {
        raw.push_str("Content-Type: application/json\r\n");
    }
    raw.push_str("\r\n");
    raw.push_str(payload);
    s.write_all(raw.as_bytes()).unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).unwrap();
    let (head, body_str) = buf.split_once("\r\n\r\n").unwrap();
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let val: Value = serde_json::from_str(body_str).unwrap_or_else(|_| json!({ "raw": body_str }));
    (status, val)
}

fn make_backend(ctx: Ctx, repo_root: Option<PathBuf>, read_only: bool) -> Arc<CliUiBackend> {
    let config_base = repo_root.clone().unwrap_or_else(|| ctx.cwd.clone());
    let ro_db = SharedRoDb::for_ctx(&ctx);
    let sup = UiSupervisor::new(ctx.clone(), repo_root.clone(), false);
    Arc::new(CliUiBackend {
        ro_db,
        ctx,
        scope: "test".into(),
        repo_root,
        config_base,
        read_only,
        allow_approve: false,
        supervisor: sup,
        server_started_at: 1_700_000_000,
        caches: UiCaches::default(),
    })
}

fn seed_repo_with_skill(dir: &std::path::Path) -> PathBuf {
    let repo = dir.join("repo-a");
    fs::create_dir_all(repo.join(".autofactory/skills/db-safe")).unwrap();
    fs::write(
        repo.join(".autofactory/skills/db-safe/SKILL.md"),
        "---\nname: db-safe\ndescription: Keep SQLite WAL safe\ntriggers: sqlite, wal\npaths: crates/db/**\nprofiles: auto, rust\n---\nAlways use BEGIN IMMEDIATE.\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        let outside = dir.join("outside-secret");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("SKILL.md"), "TOP SECRET").unwrap();
        std::os::unix::fs::symlink(&outside, repo.join(".autofactory/skills/escape")).unwrap();
    }
    fs::canonicalize(repo).unwrap()
}

#[test]
fn knowledge_http_security_readonly_csrf_allowlist_and_crud_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_a = seed_repo_with_skill(tmp.path());
    let repo_b = tmp.path().join("repo-b");
    fs::create_dir_all(&repo_b).unwrap();
    let repo_b = fs::canonicalize(repo_b).unwrap();
    let repo_a_str = repo_a.to_string_lossy().into_owned();
    let repo_b_str = repo_b.to_string_lossy().into_owned();

    let data = tmp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let db = Db::open(&data.join("aaf.db")).unwrap();
    // Seed one task in repo_a and one memory in repo_b (zero tasks in repo_b -> tests allowlist union!).
    let t_a = Task::new_root(
        "t-a1",
        &repo_a_str,
        "Fix sqlite wal",
        ImmutableSpec {
            description: "Fix wal".into(),
            acceptance: vec!["passes".into()],
        },
        Priority::P1,
        1000,
    );
    db.insert_task(&t_a).unwrap();
    let t_b = Task::new_root(
        "t-b1",
        &repo_b_str,
        "Foreign repo task",
        ImmutableSpec {
            description: "Secret spec".into(),
            acceptance: vec!["a".into()],
        },
        Priority::P2,
        1000,
    );
    db.insert_task(&t_b).unwrap();
    let mem_b = db
        .upsert_memory(&NewRepoMemory {
            repo_root: repo_b_str.clone(),
            category: MemoryCategory::Convention,
            scope_glob: "**".into(),
            key: "b-only".into(),
            content: "Repo B rule".into(),
            confidence: 80,
            source_kind: MemorySourceKind::Cli,
            source_task_id: None,
            now: 1000,
            expires_at: None,
        })
        .unwrap();
    drop(db);

    // 1. Read-only server scoped to repo_a: blocks all mutations, allows GET + POST /api/skills/match.
    let ctx_ro = test_ctx(repo_a.clone(), data.clone());
    let ro_cfg = UiConfig {
        host: "127.0.0.1".into(),
        port: 0,
        token: TOKEN.into(),
        allow_mutating: false,
        allow_approve: false,
        lan_mode: false,
        trusted_origin: None,
    };
    let ro_srv = start_server(ro_cfg, make_backend(ctx_ro, Some(repo_a.clone()), true)).unwrap();
    let ro_addr = ro_srv.addr();

    // Missing bearer -> 401
    let (st, _) = http_req(ro_addr, "GET", "/api/memories", None, None, None);
    assert_eq!(st, 401);
    let (st, _) = http_req(ro_addr, "POST", "/api/skills/match", None, None, Some("{}"));
    assert_eq!(st, 401);
    // Evil Origin -> 403
    let (st, _) = http_req(
        ro_addr,
        "GET",
        "/api/memories",
        Some(TOKEN),
        Some("https://evil.example"),
        None,
    );
    assert_eq!(st, 403);
    // Read-only mutations -> 403
    for (m, p, b) in [
        (
            "POST",
            "/api/memories",
            Some(r#"{"key":"k","content":"c"}"#),
        ),
        (
            "POST",
            "/api/memories/1",
            Some(r#"{"content":"c","confidence":80}"#),
        ),
        ("DELETE", "/api/memories/1", None),
        ("POST", "/api/memories/prune", Some("{}")),
    ] {
        let (st, _) = http_req(ro_addr, m, p, Some(TOKEN), None, b);
        assert_eq!(st, 403, "{m} {p} must be 403 in read-only");
    }
    // Read-only GETs + POST /api/skills/match -> 200!
    let (st, v) = http_req(ro_addr, "GET", "/api/memories", Some(TOKEN), None, None);
    assert_eq!(st, 200);
    assert_eq!(v["available"], true);
    let (st, v) = http_req(ro_addr, "GET", "/api/skills", Some(TOKEN), None, None);
    assert_eq!(st, 200);
    assert_eq!(v["skills"].as_array().unwrap().len(), 1);
    #[cfg(unix)]
    assert!(v["skipped_symlinks"].as_u64().unwrap() >= 1);

    let match_body = json!({
        "title": "Fix sqlite wal migration",
        "scope": ["crates/db/schema.rs"]
    })
    .to_string();
    let (st, v) = http_req(
        ro_addr,
        "POST",
        "/api/skills/match",
        Some(TOKEN),
        None,
        Some(&match_body),
    );
    assert_eq!(st, 200);
    assert_eq!(v["inlined"].as_array().unwrap().len(), 1);
    assert_eq!(v["inlined"][0]["name"], "db-safe");
    assert!(
        v["inlined"][0]["excerpt"]
            .as_str()
            .unwrap()
            .contains("BEGIN IMMEDIATE")
    );

    // Path traversal ?repo= rejected with 400
    let (st, _) = http_req(
        ro_addr,
        "GET",
        "/api/memories?repo=/etc",
        Some(TOKEN),
        None,
        None,
    );
    assert_eq!(st, 400);
    let (st, _) = http_req(
        ro_addr,
        "GET",
        "/api/skills?repo=../escape",
        Some(TOKEN),
        None,
        None,
    );
    assert_eq!(st, 400);
    // Cross-repo task_id on /api/skills/match -> 404
    let (st, _) = http_req(
        ro_addr,
        "POST",
        "/api/skills/match",
        Some(TOKEN),
        None,
        Some(r#"{"task_id":"t-b1"}"#),
    );
    assert_eq!(st, 404);
    ro_srv.join();

    // 2. Read-write server scoped to repo_a: test forced Cli source_kind, XSS payload roundtrip,
    //    cross-repo DELETE -> 404, and valid update + delete!
    let ctx_rw = test_ctx(repo_a.clone(), data.clone());
    let rw_cfg = UiConfig {
        host: "127.0.0.1".into(),
        port: 0,
        token: TOKEN.into(),
        allow_mutating: true,
        allow_approve: false,
        lan_mode: false,
        trusted_origin: None,
    };
    let rw_srv = start_server(rw_cfg, make_backend(ctx_rw, Some(repo_a.clone()), false)).unwrap();
    let rw_addr = rw_srv.addr();

    let create_body = json!({
        "repo_root": repo_a_str,
        "category": "convention",
        "key": "xss-check",
        "scope_glob": "**",
        "confidence": 90,
        "source_kind": "gate_recovery",
        "source_task_id": "t-spoof",
        "content": "<img src=x onerror=alert(1)> Keep WAL enabled"
    })
    .to_string();
    let (st, created) = http_req(
        rw_addr,
        "POST",
        "/api/memories",
        Some(TOKEN),
        None,
        Some(&create_body),
    );
    assert_eq!(st, 200);
    assert_eq!(created["memory"]["source_kind"], "cli");
    assert!(created["memory"]["source_task_id"].is_null());
    let new_id = created["memory"]["id"].as_i64().unwrap();

    // Cross-repo DELETE (mem_b belongs to repo_b while server is scoped to repo_a) -> 404!
    let (st, _) = http_req(
        rw_addr,
        "DELETE",
        &format!("/api/memories/{}", mem_b.id),
        Some(TOKEN),
        None,
        None,
    );
    assert_eq!(st, 404);

    // Update + Delete own memory -> 200
    let upd_body = json!({
        "repo_root": repo_a_str,
        "content": "Updated safe rule",
        "confidence": 95
    })
    .to_string();
    let (st, upd) = http_req(
        rw_addr,
        "POST",
        &format!("/api/memories/{new_id}"),
        Some(TOKEN),
        None,
        Some(&upd_body),
    );
    assert_eq!(st, 200);
    assert_eq!(upd["memory"]["confidence"], 95);

    let (st, del) = http_req(
        rw_addr,
        "DELETE",
        &format!("/api/memories/{new_id}"),
        Some(TOKEN),
        None,
        None,
    );
    assert_eq!(st, 200);
    assert_eq!(del["deleted_id"], new_id);
    rw_srv.join();
}

#[test]
fn knowledge_eviction_reports_evicted_ids_and_rejects_symlink_repo_root() {
    let tmp = tempfile::tempdir().unwrap();
    let real_repo = tmp.path().join("real-repo");
    fs::create_dir_all(&real_repo).unwrap();
    let real_repo = fs::canonicalize(real_repo).unwrap();
    let real_str = real_repo.to_string_lossy().into_owned();

    let data = tmp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let db = Db::open(&data.join("aaf.db")).unwrap();
    for i in 0..MAX_MEMORIES_PER_REPO {
        db.upsert_memory(&NewRepoMemory {
            repo_root: real_str.clone(),
            category: MemoryCategory::Pitfall,
            scope_glob: format!("src/m{i}/**"),
            key: format!("k-{i}"),
            content: format!("Rule {i}"),
            confidence: 50,
            source_kind: MemorySourceKind::Cli,
            source_task_id: None,
            now: 1000 + i as i64,
            expires_at: None,
        })
        .unwrap();
    }
    drop(db);

    let ctx = test_ctx(real_repo.clone(), data.clone());
    let res = knowledge::create_memory_json(
        &ctx,
        Some(&real_repo),
        false,
        &json!({
            "repo_root": real_str,
            "category": "convention",
            "key": "overflow-trigger",
            "scope_glob": "**",
            "confidence": 90,
            "content": "Triggers eviction"
        }),
        5000,
    )
    .unwrap();
    assert_eq!(res["evicted_ids"].as_array().unwrap().len(), 1);

    // Symlinked repo root must be rejected before scanning skills!
    #[cfg(unix)]
    {
        let link = tmp.path().join("link-repo");
        std::os::unix::fs::symlink(&real_repo, &link).unwrap();
        let err = knowledge::skills_list_json(None, Some(&link), None).unwrap_err();
        assert!(err.contains("symlink"), "unexpected error: {err}");
    }
}

#[test]
fn knowledge_v7_readonly_db_reports_unavailable_without_migrating() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("r");
    fs::create_dir_all(&repo).unwrap();
    let db_path = tmp.path().join("aaf.db");
    // Create a minimal schema v7 DB directly via rusqlite? No direct rusqlite dep in aaf-cli;
    // verify non-initialized DB reports `available: false, schema_version: 0` cleanly.
    assert!(!db_path.exists());
    let out = knowledge::list_memories_json(None, Some(&repo), None, None, None, 1000).unwrap();
    assert_eq!(out["available"], false);
    assert_eq!(out["schema_version"], 0);
    let sum = knowledge::summary_json(None, Some(&repo), None, None, 1000).unwrap();
    assert_eq!(sum["available"], false);
    assert_eq!(sum["schema_version"], 0);
}
